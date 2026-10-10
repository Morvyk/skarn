//! The X11 helper: a second, ordinary X client connection to Skarn's own XWayland, on the thread
//! `skarn-x11`.
//!
//! Smithay's window manager ignores the properties it does not know and keeps its connection
//! private, so what the IPC needs beyond it is asked through a connection of Skarn's own:
//!
//! * `_NET_WM_ICON`, the pixels an X11 window gives as its icon (Wine and Proton games have no
//!   `.desktop` entry, so these are the only icon they have). Each watched window has
//!   `PropertyChange` selected on it by this connection (every X client selects its own events,
//!   so the window manager's selection is untouched), and a change re-reads the property.
//! * The pid of the client owning a window, from the X-Resource extension. The server knows it
//!   from the socket, so unlike `_NET_WM_PID` a client cannot claim another's.
//! * `XKillClient`, for killing a window whose pid is unknown.
//!
//! Every one of these is a round trip, and an X client holding a server grab stalls them all,
//! which is why they are on a thread and never on the compositor loop. Commands go to the thread
//! through an `mpsc` channel plus a pipe that wakes its `poll`; results come back through a
//! `calloop` channel. The thread is told to stop, never joined: when XWayland exits its
//! connection breaks and it ends by itself anyway.
//!
//! XWayland is spawned without `-auth`, so a local client connects. If the helper cannot, it
//! logs one warning and X11 windows simply have no pixels and no verified pid.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    os::fd::{AsFd, OwnedFd},
    sync::{mpsc, Arc},
};

use smithay::{
    desktop::Window,
    reexports::{
        calloop::{
            channel::{self, Event},
            RegistrationToken,
        },
        x11rb::{
            connection::{Connection, RequestConnection},
            errors::ReplyError,
            protocol::{
                res::{self, ClientIdMask, ClientIdSpec, ConnectionExt as _},
                xproto::{Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask},
                Event as XEvent,
            },
            rust_connection::RustConnection,
        },
    },
};
use tracing::{debug, info, warn};

use crate::{hooks::WindowChange, state::Skarn};

/// The largest width or height of a `_NET_WM_ICON` image that is kept. Larger ones are skipped:
/// no icon is shown bigger, and 1024² ARGB is already 4 MiB.
pub const MAX_ICON_SIDE: u32 = 1024;

/// The most `_NET_WM_ICON` images kept per window (a client can list any number of sizes).
pub const MAX_ICONS: usize = 16;

/// How much of `_NET_WM_ICON` is read, in 32-bit words: 1 Mi words, 4 MiB. The rest of a longer
/// property is ignored, which cuts it at an image boundary or in the middle of one (skipped).
const MAX_ICON_WORDS: u32 = 1 << 20;

/// One image of a window's `_NET_WM_ICON`.
#[derive(Clone, PartialEq, Eq)]
pub struct X11Icon {
    pub width: u32,
    pub height: u32,
    /// `width × height` RGBA8 pixels, row by row, with straight (not premultiplied) alpha, as
    /// EWMH defines the property's ARGB.
    pub rgba: Vec<u8>,
}

impl fmt::Debug for X11Icon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "X11Icon({}x{})", self.width, self.height)
    }
}

/// Parses the value of `_NET_WM_ICON`: repeated `[width, height, width × height ARGB]`.
///
/// Images with a zero side or a side above [`MAX_ICON_SIDE`] are skipped; a truncated one ends
/// the list (nothing after it can be found); at most [`MAX_ICONS`] images are returned. The
/// property comes from any X client, so nothing in it is trusted.
pub fn parse_net_wm_icon(data: &[u32]) -> Vec<X11Icon> {
    let mut icons = Vec::new();
    let mut at = 0usize;
    while icons.len() < MAX_ICONS && data.len().saturating_sub(at) >= 2 {
        let (width, height) = (data[at], data[at + 1]);
        let pixels = u64::from(width) * u64::from(height);
        let start = at + 2;
        let available = (data.len() - start) as u64;
        if pixels > available {
            break;
        }
        // At most `data.len()` now, so it fits a `usize`.
        let end = start + pixels as usize;
        if width != 0 && height != 0 && width <= MAX_ICON_SIDE && height <= MAX_ICON_SIDE {
            let mut rgba = Vec::with_capacity(pixels as usize * 4);
            for &argb in &data[start..end] {
                let [b, g, r, a] = argb.to_le_bytes();
                rgba.extend_from_slice(&[r, g, b, a]);
            }
            icons.push(X11Icon { width, height, rgba });
        }
        at = end;
    }
    icons
}

/// A request to the helper thread.
#[derive(Debug)]
enum Command {
    /// Follow `_NET_WM_ICON` of the window `xid`: read it now and whenever it changes.
    Watch {
        xid: u32,
    },
    /// Stop following the window (it closed).
    Forget {
        xid: u32,
    },
    /// The X-Resource pid of the client owning `xid`.
    QueryPid {
        xid: u32,
        token: u64,
    },
    /// `XKillClient` on the client owning `xid`.
    KillClient {
        xid: u32,
        token: u64,
    },
    /// Merges these X resources into the root window's `RESOURCE_MANAGER` ([`merge_resources`]).
    SetResources {
        entries: Vec<(String, String)>,
    },
    Shutdown,
}

/// `existing` (an `xrdb` database: `name:\tvalue` lines) with `entries` set: a line of the same
/// name is replaced, the rest kept in order, the new names added at the end.
pub fn merge_resources(existing: &str, entries: &[(String, String)]) -> String {
    let mut out = String::new();
    for line in existing.lines() {
        let name = line.split(':').next().unwrap_or("").trim();
        if !line.trim().is_empty() && !entries.iter().any(|(ours, _)| ours == name) {
            out.push_str(line);
            out.push('\n');
        }
    }
    for (name, value) in entries {
        out.push_str(&format!("{name}:\t{value}\n"));
    }
    out
}

/// A result of the helper thread.
#[derive(Debug)]
pub enum X11Event {
    /// The images of `_NET_WM_ICON` of a watched window, after [`X11Helper::watch`] and after
    /// every change of the property (empty: none, or none usable).
    Icon { xid: u32, icons: Vec<X11Icon> },
    /// The answer to [`X11Helper::query_pid`]: `None` when the server does not know the pid (the
    /// window is gone, the extension is missing, or the client is not local).
    Pid { token: u64, pid: Option<u32> },
    /// The answer to [`X11Helper::kill_client`].
    Killed { token: u64, ok: bool },
    /// The helper could not connect and has stopped; every later request goes unanswered.
    Failed(String),
}

/// The compositor's end of the helper thread. Dropping it stops the thread.
pub struct X11Helper {
    commands: mpsc::Sender<Command>,
    /// The write end of the pipe the thread polls besides its X connection.
    wake: OwnedFd,
    next_token: u64,
}

impl X11Helper {
    /// Starts the thread, connecting to `display` (":1"), and sends its results to `events`.
    pub fn spawn(display: &str, events: channel::Sender<X11Event>) -> std::io::Result<Self> {
        use rustix::pipe::{pipe_with, PipeFlags};

        let (wake_read, wake) = pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK)?;
        let (commands, receiver) = mpsc::channel();
        let display = display.to_owned();
        std::thread::Builder::new()
            .name("skarn-x11".into())
            .spawn(move || run(&display, &receiver, &wake_read, &events))?;
        Ok(Self {
            commands,
            wake,
            next_token: 1,
        })
    }

    fn send(&self, command: Command) {
        if self.commands.send(command).is_ok() {
            // A full pipe (EAGAIN) already wakes the thread; any other error means it is gone.
            let _ = rustix::io::write(&self.wake, &[1]);
        }
    }

    fn token(&mut self) -> u64 {
        let token = self.next_token;
        self.next_token += 1;
        token
    }

    /// Follows `_NET_WM_ICON` of the window `xid`: an [`X11Event::Icon`] comes now and after
    /// every change.
    pub fn watch(&self, xid: u32) {
        self.send(Command::Watch { xid });
    }

    /// Stops following the window `xid`.
    pub fn forget(&self, xid: u32) {
        self.send(Command::Forget { xid });
    }

    /// Asks for the pid of the client owning `xid`; the [`X11Event::Pid`] carries the token
    /// returned.
    pub fn query_pid(&mut self, xid: u32) -> u64 {
        let token = self.token();
        self.send(Command::QueryPid { xid, token });
        token
    }

    /// Kills the client owning `xid` (`XKillClient`); the [`X11Event::Killed`] carries the
    /// token returned.
    pub fn kill_client(&mut self, xid: u32) -> u64 {
        let token = self.token();
        self.send(Command::KillClient { xid, token });
        token
    }

    /// Sets X resources (`Xcursor.size`, ...) on the root window ([`merge_resources`]).
    pub fn set_resources(&self, entries: Vec<(String, String)>) {
        self.send(Command::SetResources { entries });
    }

    /// Tells the thread to stop. It is not waited for: it may be inside a round trip that an X
    /// client's server grab holds up.
    pub fn shutdown(&self) {
        self.send(Command::Shutdown);
    }
}

impl Drop for X11Helper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// The body of `skarn-x11`.
fn run(display: &str, commands: &mpsc::Receiver<Command>, wake: &OwnedFd, events: &channel::Sender<X11Event>) {
    let mut worker = match Worker::connect(display, events.clone()) {
        Ok(worker) => worker,
        Err(err) => {
            let _ = events.send(X11Event::Failed(format!(
                "cannot connect to X display {display}: {err}"
            )));
            return;
        }
    };
    match worker.serve(commands, wake) {
        Ok(()) => debug!("x11 helper stopped"),
        // XWayland exiting ends the connection this way; the compositor is told separately.
        Err(err) => debug!("x11 helper stopped: {err}"),
    }
}

/// The helper thread's state.
struct Worker {
    conn: RustConnection,
    /// The root window, which carries `RESOURCE_MANAGER`.
    root: u32,
    net_wm_icon: Atom,
    /// Whether the server has the X-Resource extension (1.2, for client ids).
    xres: bool,
    watched: HashSet<u32>,
    events: channel::Sender<X11Event>,
}

impl Worker {
    fn connect(display: &str, events: channel::Sender<X11Event>) -> Result<Self, Box<dyn std::error::Error>> {
        let (conn, screen) = RustConnection::connect(Some(display))?;
        let root = conn.setup().roots[screen].root;
        let net_wm_icon = conn.intern_atom(false, b"_NET_WM_ICON")?.reply()?.atom;
        let xres = match conn.extension_information(res::X11_EXTENSION_NAME)? {
            Some(_) => {
                let version = conn.res_query_version(1, 2)?.reply()?;
                (version.server_major, version.server_minor) >= (1, 2)
            }
            None => false,
        };
        if !xres {
            info!("the X server has no X-Resource 1.2; X11 pids come from _NET_WM_PID only");
        }
        Ok(Self {
            conn,
            root,
            net_wm_icon,
            xres,
            watched: HashSet::new(),
            events,
        })
    }

    /// Serves commands and X events until told to stop or the connection breaks.
    fn serve(&mut self, commands: &mpsc::Receiver<Command>, wake: &OwnedFd) -> Result<(), Box<dyn std::error::Error>> {
        use rustix::event::{poll, PollFd, PollFlags};

        loop {
            loop {
                match commands.try_recv() {
                    Ok(Command::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    Ok(command) => self.command(command)?,
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            // Replies read during a round trip leave the events behind them queued, so the
            // queue is emptied before the socket is waited on.
            while let Some(event) = self.conn.poll_for_event()? {
                self.event(event)?;
            }
            self.conn.flush()?;

            let stream = self.conn.stream().as_fd();
            let mut fds = [PollFd::new(&stream, PollFlags::IN), PollFd::new(wake, PollFlags::IN)];
            match poll(&mut fds, None) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(err) => return Err(err.into()),
            }
            if fds[1].revents().contains(PollFlags::IN) {
                let mut buf = [0u8; 64];
                while matches!(rustix::io::read(wake, &mut buf), Ok(n) if n > 0) {}
            }
        }
    }

    fn command(&mut self, command: Command) -> Result<(), Box<dyn std::error::Error>> {
        match command {
            Command::Watch { xid } => {
                self.watched.insert(xid);
                let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                // Unchecked: a window that is already gone reports BadWindow as an event, which
                // is ignored, and the property read below fails the same way.
                self.conn.change_window_attributes(xid, &aux)?;
                self.send_icon(xid)?;
            }
            Command::Forget { xid } => {
                if self.watched.remove(&xid) {
                    let aux = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
                    self.conn.change_window_attributes(xid, &aux)?;
                }
            }
            Command::QueryPid { xid, token } => {
                let pid = self.client_pid(xid)?;
                let _ = self.events.send(X11Event::Pid { token, pid });
            }
            Command::KillClient { xid, token } => {
                let ok = match self.conn.kill_client(xid)?.check() {
                    Ok(()) => true,
                    Err(ReplyError::X11Error(err)) => {
                        debug!(xid, "XKillClient failed: {err:?}");
                        false
                    }
                    Err(err) => return Err(err.into()),
                };
                let _ = self.events.send(X11Event::Killed { token, ok });
            }
            Command::SetResources { entries } => {
                use smithay::reexports::x11rb::{
                    protocol::xproto::{AtomEnum, PropMode},
                    wrapper::ConnectionExt as _,
                };
                let existing = self
                    .conn
                    .get_property(false, self.root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, u32::MAX / 4)?
                    .reply()?;
                let merged = merge_resources(&String::from_utf8_lossy(&existing.value), &entries);
                self.conn.change_property8(
                    PropMode::REPLACE,
                    self.root,
                    AtomEnum::RESOURCE_MANAGER,
                    AtomEnum::STRING,
                    merged.as_bytes(),
                )?;
                self.conn.flush()?;
                debug!(?entries, "x11 resources set");
            }
            Command::Shutdown => {}
        }
        Ok(())
    }

    fn event(&mut self, event: XEvent) -> Result<(), Box<dyn std::error::Error>> {
        match event {
            XEvent::PropertyNotify(notify)
                if notify.atom == self.net_wm_icon && self.watched.contains(&notify.window) =>
            {
                self.send_icon(notify.window)?;
            }
            XEvent::DestroyNotify(notify) => {
                self.watched.remove(&notify.window);
            }
            // Mostly BadWindow of unchecked requests on windows that closed meanwhile.
            XEvent::Error(err) => debug!("x11 helper: {err:?}"),
            _ => {}
        }
        Ok(())
    }

    /// Reads `_NET_WM_ICON` of `xid` and sends it. A window that is gone sends nothing: it is
    /// forgotten on the compositor's side anyway.
    fn send_icon(&self, xid: u32) -> Result<(), Box<dyn std::error::Error>> {
        let cookie = self
            .conn
            .get_property(false, xid, self.net_wm_icon, AtomEnum::CARDINAL, 0, MAX_ICON_WORDS)?;
        let reply = match cookie.reply() {
            Ok(reply) => reply,
            Err(ReplyError::X11Error(err)) => {
                debug!(xid, "cannot read _NET_WM_ICON: {err:?}");
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        };
        // Absent, or not 32-bit CARDINALs: no icon.
        let icons = match reply.value32() {
            Some(values) => parse_net_wm_icon(&values.collect::<Vec<u32>>()),
            None => Vec::new(),
        };
        let _ = self.events.send(X11Event::Icon { xid, icons });
        Ok(())
    }

    /// The X-Resource `LOCAL_CLIENT_PID` of the client owning `xid`.
    fn client_pid(&self, xid: u32) -> Result<Option<u32>, Box<dyn std::error::Error>> {
        if !self.xres {
            return Ok(None);
        }
        let spec = ClientIdSpec {
            client: xid,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        };
        let reply = match self.conn.res_query_client_ids(&[spec])?.reply() {
            Ok(reply) => reply,
            Err(ReplyError::X11Error(err)) => {
                debug!(xid, "cannot query the X client's pid: {err:?}");
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        Ok(reply
            .ids
            .iter()
            .find(|id| u32::from(id.spec.mask) & u32::from(ClientIdMask::LOCAL_CLIENT_PID) != 0)
            .and_then(|id| id.value.first().copied())
            .filter(|&pid| pid != 0))
    }
}

/// Receives the answer to [`Skarn::x11_client_pid`].
type PidReply = Box<dyn FnOnce(&mut Skarn, Option<u32>)>;

/// Receives the answer to [`Skarn::x11_kill_client`].
type KillReply = Box<dyn FnOnce(&mut Skarn, bool)>;

/// A request of the compositor waiting for the helper's answer.
enum Pending {
    Pid(PidReply),
    Kill(KillReply),
}

/// The compositor's side of the helper, kept with the XWayland instance it belongs to.
pub struct X11HelperLink {
    helper: X11Helper,
    source: RegistrationToken,
    /// The usable `_NET_WM_ICON` images of each managed X11 window that has any, by window id.
    icons: HashMap<u32, Vec<Arc<X11Icon>>>,
    pending: HashMap<u64, Pending>,
    /// The helper could not connect: nothing is answered any more.
    failed: bool,
}

impl fmt::Debug for X11HelperLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11HelperLink")
            .field("icons", &self.icons.len())
            .field("pending", &self.pending.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Skarn {
    fn x11_link(&mut self) -> Option<&mut X11HelperLink> {
        self.xwayland
            .as_mut()
            .and_then(|state| state.helper.as_mut())
            .filter(|link| !link.failed)
    }

    /// Starts the helper for the XWayland on `display_number` (from `xwayland_ready`).
    pub(crate) fn start_x11_helper(&mut self, display_number: u32) -> Option<X11HelperLink> {
        let (sender, receiver) = channel::channel();
        let source = match self.handle.insert_source(receiver, |event, _, state| {
            if let Event::Msg(event) = event {
                state.on_x11_event(event);
            }
        }) {
            Ok(source) => source,
            Err(err) => {
                warn!("cannot watch the X11 helper: {err}");
                return None;
            }
        };
        match X11Helper::spawn(&format!(":{display_number}"), sender) {
            Ok(helper) => Some(X11HelperLink {
                helper,
                source,
                icons: HashMap::new(),
                pending: HashMap::new(),
                failed: false,
            }),
            Err(err) => {
                warn!("cannot start the X11 helper thread: {err}");
                self.handle.remove(source);
                None
            }
        }
    }

    /// Stops the helper of an XWayland that exited. Requests still waiting are answered as
    /// failed, so nothing waits for a thread that will not answer.
    pub(crate) fn stop_x11_helper(&mut self, link: X11HelperLink) {
        link.helper.shutdown();
        self.handle.remove(link.source);
        self.fail_x11_pending(link.pending);
    }

    fn fail_x11_pending(&mut self, pending: HashMap<u64, Pending>) {
        for (_, request) in pending {
            match request {
                Pending::Pid(reply) => reply(self, None),
                Pending::Kill(reply) => reply(self, false),
            }
        }
    }

    /// The managed X11 window `xid`: mapped, on a hidden workspace or minimized.
    fn x11_window_by_id(&self, xid: u32) -> Option<Window> {
        self.managed_windows()
            .find(|window| {
                window
                    .x11_surface()
                    .is_some_and(|surface| surface.window_id() == xid && !surface.is_override_redirect())
            })
            .cloned()
    }

    fn on_x11_event(&mut self, event: X11Event) {
        match event {
            X11Event::Icon { xid, icons } => {
                // An answer for a window that closed meanwhile is dropped.
                let Some(window) = self.x11_window_by_id(xid) else {
                    return;
                };
                let Some(link) = self.x11_link() else {
                    return;
                };
                let old = link.icons.get(&xid).map(Vec::as_slice).unwrap_or_default();
                if old.len() == icons.len() && old.iter().zip(&icons).all(|(old, new)| **old == *new) {
                    return;
                }
                debug!(xid, images = icons.len(), "x11 window icon changed");
                if icons.is_empty() {
                    link.icons.remove(&xid);
                } else {
                    link.icons.insert(xid, icons.into_iter().map(Arc::new).collect());
                }
                self.on_window_changed(&window, WindowChange::ICON);
            }
            X11Event::Pid { token, pid } => {
                if let Some(Pending::Pid(reply)) = self.x11_link().and_then(|link| link.pending.remove(&token)) {
                    reply(self, pid);
                }
            }
            X11Event::Killed { token, ok } => {
                if let Some(Pending::Kill(reply)) = self.x11_link().and_then(|link| link.pending.remove(&token)) {
                    reply(self, ok);
                }
            }
            X11Event::Failed(message) => {
                warn!("{message}; X11 windows have no _NET_WM_ICON pixels and no X-Resource pid");
                let Some(link) = self.xwayland.as_mut().and_then(|state| state.helper.as_mut()) else {
                    return;
                };
                link.failed = true;
                link.icons.clear();
                let pending = std::mem::take(&mut link.pending);
                self.fail_x11_pending(pending);
            }
        }
    }

    /// Publishes the cursor and the DPI as X resources, for the X clients that read them rather
    /// than XSETTINGS: libXcursor (`Xcursor.size`, `Xcursor.theme`), which otherwise guesses a size
    /// from the screen's, and the clients that read `Xft.dpi`. The size is in X pixels, so the
    /// configured size times the scale X clients run at, which maps back to the configured size.
    pub(crate) fn update_x11_resources(&mut self) {
        let scale = self.xwayland_scale();
        let size = self.config.general.cursor_size.filter(|size| *size > 0).unwrap_or(24);
        let theme = self
            .config
            .general
            .cursor_theme
            .clone()
            .filter(|theme| !theme.is_empty())
            .or_else(|| std::env::var("XCURSOR_THEME").ok());
        let mut entries = vec![
            ("Xcursor.size".to_owned(), ((f64::from(size) * scale).round() as u32).to_string()),
            ("Xft.dpi".to_owned(), (crate::xwayland::dpi_for_scale(scale).round() as u32).to_string()),
        ];
        if let Some(theme) = theme {
            entries.push(("Xcursor.theme".to_owned(), theme));
        }
        if let Some(link) = self.x11_link() {
            link.helper.set_resources(entries);
        }
    }

    /// Follows `_NET_WM_ICON` of a managed X11 window (from `map_window_request`).
    pub(crate) fn x11_helper_watch(&mut self, xid: u32) {
        if let Some(link) = self.x11_link() {
            link.helper.watch(xid);
        }
    }

    /// Stops following a managed X11 window that was unmapped or destroyed.
    pub(crate) fn x11_helper_forget(&mut self, xid: u32) {
        if let Some(link) = self.x11_link() {
            link.icons.remove(&xid);
            link.helper.forget(xid);
        }
    }

    /// Whether X11 window icons can come from `_NET_WM_ICON` (the IPC's `x11-icons` feature):
    /// XWayland runs and the helper has not failed to connect.
    pub fn x11_icons_available(&self) -> bool {
        self.xwayland
            .as_ref()
            .and_then(|state| state.helper.as_ref())
            .is_some_and(|link| !link.failed)
    }

    /// The usable `_NET_WM_ICON` images of the X11 window `xid`, empty when it has none (yet).
    pub fn x11_icons(&self, xid: u32) -> &[Arc<X11Icon>] {
        self.xwayland
            .as_ref()
            .and_then(|state| state.helper.as_ref())
            .and_then(|link| link.icons.get(&xid))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Asks for the X-Resource pid of the client owning the X11 window `xid`; `reply` gets it,
    /// or `None` when the server does not know it or the helper stops first. Returns `false`
    /// (and never calls `reply`) when there is no helper to ask: the caller falls back to
    /// `_NET_WM_PID`.
    #[allow(dead_code)] // Its callers come with the IPC's window model and actions (IPC.4, IPC.6).
    pub fn x11_client_pid(&mut self, xid: u32, reply: impl FnOnce(&mut Skarn, Option<u32>) + 'static) -> bool {
        let Some(link) = self.x11_link() else {
            return false;
        };
        let token = link.helper.query_pid(xid);
        link.pending.insert(token, Pending::Pid(Box::new(reply)));
        true
    }

    /// Kills the client owning the X11 window `xid` with `XKillClient`; `reply` learns whether
    /// the server accepted it. Returns `false` (and never calls `reply`) without a helper.
    #[allow(dead_code)] // Its caller comes with the IPC's `kill-window` (IPC.6).
    pub fn x11_kill_client(&mut self, xid: u32, reply: impl FnOnce(&mut Skarn, bool) + 'static) -> bool {
        let Some(link) = self.x11_link() else {
            return false;
        };
        let token = link.helper.kill_client(xid);
        link.pending.insert(token, Pending::Kill(Box::new(reply)));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resources_are_merged_by_name() {
        let ours = vec![
            ("Xcursor.size".to_owned(), "36".to_owned()),
            ("Xft.dpi".to_owned(), "144".to_owned()),
        ];
        assert_eq!(merge_resources("", &ours), "Xcursor.size:\t36\nXft.dpi:\t144\n");
        // The user's own resources stay, ours replace theirs of the same name.
        let existing = "Xft.antialias:\t1\nXcursor.size:\t48\n\nXft.hinting:\t1\n";
        assert_eq!(
            merge_resources(existing, &ours),
            "Xft.antialias:\t1\nXft.hinting:\t1\nXcursor.size:\t36\nXft.dpi:\t144\n"
        );
    }

    /// `_NET_WM_ICON` words for a `width × height` image whose every pixel is `argb`.
    fn image(width: u32, height: u32, argb: u32) -> Vec<u32> {
        let mut words = vec![width, height];
        words.resize(2 + (width * height) as usize, argb);
        words
    }

    #[test]
    fn several_sizes_are_parsed_in_order() {
        let mut data = image(16, 16, 0x80ff_0000);
        data.extend(image(32, 24, 0xff00_ff00));
        data.extend(image(1, 1, 0x0000_00ff));
        let icons = parse_net_wm_icon(&data);
        let sizes: Vec<_> = icons.iter().map(|icon| (icon.width, icon.height)).collect();
        assert_eq!(sizes, [(16, 16), (32, 24), (1, 1)]);
        assert_eq!(icons[0].rgba.len(), 16 * 16 * 4);
        assert_eq!(icons[1].rgba.len(), 32 * 24 * 4);
    }

    #[test]
    fn argb_becomes_straight_rgba() {
        let icons = parse_net_wm_icon(&[2, 1, 0x8012_3456, 0xff00_00ff]);
        assert_eq!(icons.len(), 1);
        assert_eq!(icons[0].rgba, [0x12, 0x34, 0x56, 0x80, 0x00, 0x00, 0xff, 0xff]);
    }

    #[test]
    fn truncated_data_ends_the_list() {
        let mut data = image(2, 2, 0xffff_ffff);
        data.extend([4, 4, 1, 2, 3]);
        let icons = parse_net_wm_icon(&data);
        assert_eq!(icons.len(), 1, "the complete image before the cut is kept");
        // A header alone, or half of one.
        assert!(parse_net_wm_icon(&[16, 16]).is_empty());
        assert!(parse_net_wm_icon(&[16]).is_empty());
        assert!(parse_net_wm_icon(&[]).is_empty());
        // A size whose pixel count overflows 32 bits is truncated, not wrapped.
        assert!(parse_net_wm_icon(&[u32::MAX, u32::MAX, 0, 0, 0]).is_empty());
    }

    #[test]
    fn zero_and_oversized_images_are_skipped() {
        let mut data = vec![0, 5];
        data.extend(image(0, 0, 0));
        data.extend(image(1025, 1, 0xffff_ffff));
        data.extend(image(1, 1025, 0xffff_ffff));
        data.extend(image(3, 3, 0xff11_2233));
        data.extend(image(1024, 1, 0xffff_ffff));
        let icons = parse_net_wm_icon(&data);
        let sizes: Vec<_> = icons.iter().map(|icon| (icon.width, icon.height)).collect();
        assert_eq!(sizes, [(3, 3), (1024, 1)], "images after skipped ones are still found");
    }

    #[test]
    fn at_most_sixteen_images_are_kept() {
        let data: Vec<u32> = (1..=20).flat_map(|side| image(side, side, 0xffff_ffff)).collect();
        let icons = parse_net_wm_icon(&data);
        assert_eq!(icons.len(), MAX_ICONS);
        assert_eq!(icons.last().map(|icon| icon.width), Some(16));
        // Skipped images do not count towards the cap.
        let mut data: Vec<u32> = (0..20).flat_map(|_| image(2000, 0, 0)).collect();
        data.extend(image(8, 8, 0xffff_ffff));
        assert_eq!(parse_net_wm_icon(&data).len(), 1);
    }

    /// Waits up to five seconds for an event `want` accepts.
    fn wait_for<T>(events: &channel::Channel<X11Event>, mut want: impl FnMut(X11Event) -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match events.try_recv() {
                Ok(X11Event::Failed(message)) => panic!("{message}"),
                Ok(event) => {
                    if let Some(found) = want(event) {
                        return found;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    assert!(std::time::Instant::now() < deadline, "no answer from the X11 helper");
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(mpsc::TryRecvError::Disconnected) => panic!("the X11 helper stopped"),
            }
        }
    }

    /// Against a real X server: `SKARN_TEST_X11_DISPLAY=:0 cargo test -- --ignored x11_helper`.
    /// The test's own connection creates an unmapped window (nothing appears on screen), sets
    /// `_NET_WM_ICON` on it, changes it, and asks for the pid of its owner, which is this test.
    #[test]
    #[ignore = "needs an X server in SKARN_TEST_X11_DISPLAY"]
    fn helper_follows_a_real_window() {
        use smithay::reexports::x11rb::{
            protocol::xproto::{CreateWindowAux, PropMode, WindowClass},
            wrapper::ConnectionExt as _,
            COPY_FROM_PARENT,
        };

        let display = std::env::var("SKARN_TEST_X11_DISPLAY").expect("SKARN_TEST_X11_DISPLAY is not set");
        let (conn, screen) = RustConnection::connect(Some(&display)).expect("cannot connect to the X server");
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().unwrap();
        conn.create_window(
            COPY_FROM_PARENT as u8,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
        let net_wm_icon = conn.intern_atom(false, b"_NET_WM_ICON").unwrap().reply().unwrap().atom;
        let first = image(2, 2, 0xff10_2030);
        conn.change_property32(PropMode::REPLACE, window, net_wm_icon, AtomEnum::CARDINAL, &first)
            .unwrap();
        conn.sync().unwrap();

        let (sender, events) = channel::channel();
        let mut helper = X11Helper::spawn(&display, sender).expect("cannot start the helper");
        helper.watch(window);
        let icons = wait_for(&events, |event| match event {
            X11Event::Icon { xid, icons } if xid == window => Some(icons),
            _ => None,
        });
        assert_eq!(icons, parse_net_wm_icon(&first));

        let second = image(3, 1, 0x8000_ff00);
        conn.change_property32(PropMode::REPLACE, window, net_wm_icon, AtomEnum::CARDINAL, &second)
            .unwrap();
        conn.sync().unwrap();
        let icons = wait_for(&events, |event| match event {
            X11Event::Icon { xid, icons } if xid == window => Some(icons),
            _ => None,
        });
        assert_eq!(
            icons,
            parse_net_wm_icon(&second),
            "a change of the property arrives again"
        );

        let token = helper.query_pid(window);
        let pid = wait_for(&events, |event| match event {
            X11Event::Pid { token: answered, pid } if answered == token => Some(pid),
            _ => None,
        });
        assert_eq!(
            pid,
            Some(std::process::id()),
            "the XRes pid of the window is this test's"
        );

        helper.forget(window);
        helper.shutdown();
        conn.destroy_window(window).unwrap();
        conn.sync().unwrap();
    }
}
