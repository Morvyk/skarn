//! The clipboard feed and restore (01 §6.3.9, contract A21): Skarn's side of the clipboard
//! history the panel helper keeps.
//!
//! * **The feed.** Every new owner of the clipboard comes through
//!   [`Skarn::on_clipboard_changed`] and gets a new serial. Skarn's filters (01 §9.4) run first:
//!   an offer carrying [`PASSWORD_HINT`] (a password manager's secret) is never offered at all,
//!   nor one from an app of `[panel.clipboard] ignore_apps`, nor a sandboxed app's without
//!   `record_sandboxed`, nor a history entry put back; the primary selection is never reported.
//!   What passes is offered (`ClipboardOffered`: the mime types and who owns it), and the helper
//!   answers with the one mime type it wants (`ClipboardWant`), or nothing. For that want only,
//!   and only while the selection is still the one offered (a stale serial is dropped), Skarn
//!   makes a pipe, hands the write end to the owner (the client through Smithay, an X client
//!   through the XWM, or Skarn's own writers), closes its copy and sends the read end
//!   (`ClipboardData`). Skarn never reads the pipe: the bytes go from the owner to the helper.
//! * **Restore.** [`Skarn::panel_clipboard_restore`] asks for an entry; the answer carries one
//!   sealed memfd per form, which are copied (on `skarn-panel-img` when large, contract A8) into
//!   an owned selection Skarn then serves as its own, marked as from the history so that the
//!   feed does not offer it back. A restore overtaken by a newer one, or by a new selection, is
//!   dropped.
//!
//! Who a client is (its pid, its app id, whether it is sandboxed) is looked up here, and only
//! while the panel is on: the app id is the one of the client's most recently focused toplevel,
//! or its security context's for a sandboxed client, which cannot choose it. An X client's
//! selection names no window, so it is taken to be the focused X11 window's. Contents are never
//! logged.

use std::{os::fd::OwnedFd, sync::Arc};

use rustix::pipe::{pipe_with, PipeFlags};
use skarn_panel_proto::{
    common::bounds,
    panel::{ClipId, ClipSource, Req, ReqId, ToHelper},
};
use smithay::{
    reexports::wayland_server::{Client, Resource},
    wayland::{
        seat::WaylandFocus,
        selection::{data_device::request_data_device_client_selection, SelectionTarget},
    },
};
use tracing::{debug, warn};

use super::{
    images::{Copied, CopyError},
    NotConnected, ProtocolError, ReplyTarget,
};
use skarn_ipc::{ErrorBody, ErrorCode};
use crate::{
    client::{client_role, ClientRole},
    hooks::ClipboardOwner,
    ipc::JobId,
    panel::config::ClipboardConfig,
    selection::{OwnedSelection, MAX_OWNED_BYTES},
    state::{KeyboardFocusTarget, Skarn},
};

/// The mime type a password manager (KeePassXC) adds to a selection that holds a secret: such
/// a selection is never offered to the helper, whatever the configuration says.
pub const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";

/// Where the data of an offered selection comes from.
#[derive(Debug)]
enum Feed {
    /// The seat's client selection (`wl_data_device` or data-control).
    Client,
    /// An X client's, through the XWM.
    X11,
    /// Skarn's own.
    Skarn(Arc<OwnedSelection>),
}

/// The current selection as offered to the helper, until it wants a mime type of it.
#[derive(Debug)]
struct Offer {
    serial: u64,
    mime_types: Vec<String>,
    feed: Feed,
}

/// The feed's state: the core's field `clipboard`.
#[derive(Debug, Default)]
pub struct ClipboardFeed {
    /// Bumped at every change of the clipboard's owner while the panel is on.
    serial: u64,
    /// The current selection's offer, if it was offered and not wanted yet.
    offer: Option<Offer>,
    /// Restores answered so far: only the latest one is put on the clipboard.
    restores: u64,
}

impl ClipboardFeed {
    /// The link is gone: its helper's wants with it.
    pub(super) fn link_down(&mut self) {
        self.offer = None;
    }

    /// The serial of the clipboard's current owner.
    #[cfg(test)]
    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }
}

/// Whether a selection offering `mime_types`, owned by `source`, may be recorded under `config`
/// (01 §9.4): never one a password manager marks secret, nor one of `ignore_apps` (their app
/// ids, compared without regard to ASCII case), nor a sandboxed app's without
/// `record_sandboxed`.
pub fn recordable(mime_types: &[String], source: &ClipSource, config: &ClipboardConfig) -> bool {
    if mime_types.iter().any(|mime| mime.eq_ignore_ascii_case(PASSWORD_HINT)) {
        debug!("a selection a password manager marks secret is not recorded");
        return false;
    }
    if let Some(app_id) = &source.app_id {
        if config
            .ignore_apps
            .iter()
            .any(|ignored| ignored.eq_ignore_ascii_case(app_id))
        {
            debug!(app_id, "a selection of an ignored app is not recorded");
            return false;
        }
    }
    if source.sandboxed && !config.record_sandboxed {
        debug!("a sandboxed app's selection is not recorded");
        return false;
    }
    true
}

/// The mime types of an offer within the protocol's bounds: none longer than a string may be,
/// and at most [`bounds::MIME_TYPES`] of them, the ones the helper records (images and text)
/// kept first.
pub fn offerable(mime_types: Vec<String>) -> Vec<String> {
    let (mut kept, rest): (Vec<String>, Vec<String>) = mime_types
        .into_iter()
        .filter(|mime| !mime.is_empty() && mime.len() <= bounds::STRING)
        .partition(|mime| {
            mime.starts_with("image/") || mime.starts_with("text/") || matches!(mime.as_str(), "UTF8_STRING" | "STRING")
        });
    kept.extend(rest);
    kept.truncate(bounds::MIME_TYPES);
    kept
}

impl Skarn {
    /// The body of [`Skarn::on_clipboard_changed`]: the new owner's selection is offered to the
    /// helper when the filters let it through; a cleared clipboard is told as such.
    pub(crate) fn panel_clipboard_changed(&mut self, owner: &ClipboardOwner) {
        if !self.panel.enabled {
            return;
        }
        let feed = &mut self.panel.core.clipboard;
        feed.serial += 1;
        feed.offer = None;
        let serial = feed.serial;
        if !self.panel.config.clipboard.enable || !self.panel.core.connected() {
            return;
        }
        let (mime_types, source, feed) = match owner {
            ClipboardOwner::None => {
                self.panel_queue(ToHelper::ClipboardCleared);
                return;
            }
            // Put back from the history: recording it again would only move it to the top.
            ClipboardOwner::Skarn { from_history: true, .. } => return,
            ClipboardOwner::Skarn { selection, .. } => (
                selection.mime_types(),
                ClipSource::default(),
                Feed::Skarn(selection.clone()),
            ),
            ClipboardOwner::X11 { mime_types } => {
                let source = ClipSource {
                    app_id: self.focused_x11_app_id(),
                    x11: true,
                    ..ClipSource::default()
                };
                (mime_types.clone(), source, Feed::X11)
            }
            ClipboardOwner::Client { source, client } => {
                (source.mime_types(), self.clip_source(client.as_ref()), Feed::Client)
            }
        };
        if !recordable(&mime_types, &source, &self.panel.config.clipboard) {
            return;
        }
        let mime_types = offerable(mime_types);
        if mime_types.is_empty() {
            return;
        }
        self.panel.core.clipboard.offer = Some(Offer {
            serial,
            mime_types: mime_types.clone(),
            feed,
        });
        self.panel_queue(ToHelper::ClipboardOffered {
            serial,
            mime_types,
            source,
        });
    }

    /// Who `client` is, for an offer.
    pub(crate) fn clip_source(&self, client: Option<&Client>) -> ClipSource {
        let Some(client) = client else {
            return ClipSource::default();
        };
        let pid = client
            .get_credentials(&self.display_handle)
            .ok()
            .and_then(|credentials| u32::try_from(credentials.pid).ok())
            .filter(|pid| *pid != 0);
        let (sandboxed, context_app_id) = match client_role(client) {
            Some(ClientRole::Sandboxed(context)) => (true, context.app_id.clone()),
            _ => (false, None),
        };
        let app_id = context_app_id.or_else(|| {
            self.managed_windows()
                .filter(|window| window.wl_surface().and_then(|surface| surface.client()).as_ref() == Some(client))
                .max_by_key(|window| crate::window::focus_stamp(window))
                .map(crate::window::app_id)
        });
        ClipSource {
            app_id: app_id.filter(|app_id| !app_id.is_empty() && app_id.len() <= bounds::STRING),
            pid,
            sandboxed,
            x11: false,
        }
    }

    /// The app id of the X11 window with the keyboard focus, if one has it.
    pub(crate) fn focused_x11_app_id(&self) -> Option<String> {
        match self.keyboard_focus()? {
            KeyboardFocusTarget::Window(window) if window.x11_surface().is_some() => {
                Some(crate::window::app_id(&window))
                    .filter(|app_id| !app_id.is_empty() && app_id.len() <= bounds::STRING)
            }
            _ => None,
        }
    }

    /// The helper wants `mime_type` of the selection it was offered with `serial`: once, and only
    /// while that selection is still the clipboard's, a pipe goes from its owner to the helper.
    pub(super) fn panel_clipboard_want(&mut self, serial: u64, mime_type: String) {
        let feed = &mut self.panel.core.clipboard;
        let Some(offer) = feed.offer.as_ref().filter(|offer| offer.serial == serial) else {
            debug!(serial, "a clipboard want for a selection no longer offered; dropped");
            return;
        };
        if !offer.mime_types.contains(&mime_type) {
            debug!(serial, "a clipboard want of a type not offered; dropped");
            return;
        }
        let Some(offer) = feed.offer.take() else {
            return;
        };
        // Blocking ends: the owner may write synchronously, and the helper reads asynchronously.
        let (read, write) = match pipe_with(PipeFlags::CLOEXEC) {
            Ok(pipe) => pipe,
            Err(err) => {
                warn!("cannot make a pipe for the clipboard history: {err}");
                return;
            }
        };
        match offer.feed {
            Feed::Client => {
                if let Err(err) = request_data_device_client_selection(&self.seat, mime_type.clone(), write) {
                    debug!(serial, "cannot ask the clipboard's owner for its data: {err}");
                    return;
                }
            }
            Feed::X11 => {
                let seat = self.seat.clone();
                crate::xwayland::wayland_selection_requested(
                    self,
                    SelectionTarget::Clipboard,
                    mime_type.clone(),
                    write,
                    seat,
                );
            }
            Feed::Skarn(selection) => self.write_owned_selection(&selection, &mime_type, write),
        }
        self.panel_queue_with(ToHelper::ClipboardData { serial, mime_type }, vec![read]);
    }

    /// Asks the helper for the history's `entry`, which then becomes the clipboard, served by
    /// Skarn (the clipboard manager's pick). The reply also comes to the UI as a
    /// [`super::PanelEvent::Reply`] with [`ReplyTarget::ClipboardRestore`].
    pub fn panel_clipboard_restore(&mut self, entry: ClipId) -> Result<ReqId, NotConnected> {
        self.panel_request(Req::ClipboardRestore { entry }, ReplyTarget::ClipboardRestore { entry })
    }

    /// The helper answered a restore with `entries` (each form's mime types) and one memfd per
    /// entry: they are copied, then offered, unless something newer came meanwhile. `job`: the IPC
    /// request that asked for it, answered once the clipboard has it (or why not).
    pub(crate) fn panel_clipboard_content(&mut self, entries: Vec<Vec<String>>, fds: Vec<OwnedFd>, job: Option<JobId>) {
        let feed = &mut self.panel.core.clipboard;
        feed.restores += 1;
        let (restore, serial) = (feed.restores, feed.serial);
        let link = self.panel.core.link_serial();
        self.panel_copy_memfds(fds, MAX_OWNED_BYTES as u64, move |state: &mut Skarn, copied: Copied| {
            let result = state.panel_clipboard_copied(entries, copied, restore, serial, link);
            if let Some(job) = job {
                state.ipc_clipboard_copied(job, result);
            }
        });
    }

    /// A restore's memfds were copied (or not): whether the entry is on the clipboard now.
    fn panel_clipboard_copied(
        &mut self,
        entries: Vec<Vec<String>>,
        copied: Copied,
        restore: u64,
        serial: u64,
        link: Option<u64>,
    ) -> Result<(), ErrorBody> {
        let io = |message: String| ErrorBody::new(ErrorCode::IoError, message);
        let bytes = match copied {
            Ok(bytes) => bytes,
            // Mapping it could fault when the helper shrinks it (01 §4.5).
            Err(err @ CopyError::NotSealed) => {
                if let Some(link) = link.filter(|link| self.panel.core.link_serial() == Some(*link)) {
                    self.panel_protocol_error(link, ProtocolError::Clipboard(err));
                }
                return Err(io(format!("cannot put the entry back: {err}")));
            }
            Err(err) => {
                warn!("cannot put a clipboard history entry back: {err}");
                return Err(io(format!("cannot put the entry back: {err}")));
            }
        };
        let feed = &self.panel.core.clipboard;
        if !self.panel.enabled || restore != feed.restores || serial != feed.serial {
            debug!("a clipboard history entry overtaken by a newer one or a new selection; not put back");
            return Err(ErrorBody::new(
                ErrorCode::Cancelled,
                "something else was copied meanwhile; the entry was not put back",
            ));
        }
        let selection = OwnedSelection {
            id: 0,
            entries: entries.into_iter().zip(bytes).collect(),
        };
        // A refused one is logged by the selection.
        match self.restore_owned_selection(selection) {
            0 => Err(ErrorBody::new(ErrorCode::TooLarge, "the clipboard refused the entry")),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    //! In the seat harness (a whole compositor, [`crate::input::seat_tests::Harness`]) with a
    //! test's [`Peer`] in the helper's place, as the core's own tests: wayland-client connections
    //! over socket pairs copy through `wl_data_device` and both data-control devices, and a
    //! data-control client reads what Skarn puts back.

    use std::{
        collections::HashMap,
        os::{
            fd::{AsFd, BorrowedFd, OwnedFd},
            unix::net::UnixStream,
        },
        time::{Duration, Instant},
    };

    use rustix::{fs::OFlags, io::Errno};
    use skarn_panel_proto::{
        panel::{Answer, ClipId, ClipSource, HelperHello, Req, Service, ToHelper, ToSkarn},
        testing::{sealed_memfd, Peer},
        BUILD_ID,
    };
    use smithay::utils::SERIAL_COUNTER;
    use wayland_client::{
        backend::ObjectId,
        delegate_noop, event_created_child,
        protocol::{
            wl_buffer::WlBuffer,
            wl_callback::WlCallback,
            wl_compositor::WlCompositor,
            wl_data_device::{self, WlDataDevice},
            wl_data_device_manager::WlDataDeviceManager,
            wl_data_offer::WlDataOffer,
            wl_data_source::{self, WlDataSource},
            wl_registry::{self, WlRegistry},
            wl_seat::WlSeat,
            wl_shm::{self, WlShm},
            wl_shm_pool::WlShmPool,
            wl_surface::WlSurface,
        },
        Connection, EventQueue, Proxy, QueueHandle,
    };
    use wayland_protocols::{
        ext::data_control::v1::client::{
            ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
            ext_data_control_manager_v1::ExtDataControlManagerV1,
            ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
            ext_data_control_source_v1::{self, ExtDataControlSourceV1},
        },
        xdg::shell::client::{
            xdg_surface::{self, XdgSurface},
            xdg_toplevel::XdgToplevel,
            xdg_wm_base::{self, XdgWmBase},
        },
    };
    use wayland_protocols_wlr::data_control::v1::client::{
        zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
        zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
    };

    use super::*;
    use crate::{
        client::ClientRole,
        input::seat_tests::Harness,
        panel::core::{images::INLINE_COPY, PanelEvent},
        selection::TEXT_MIME_TYPES,
    };

    const UTF8: &str = "text/plain;charset=utf-8";

    /*
     * The helper's side
     */

    /// One main-loop turn as the backend runs it: the sources, then the panel's step.
    fn turn(h: &mut Harness) {
        h.dispatch();
        h.state.panel_refresh();
    }

    /// A peer in the helper's place, past the handshake.
    fn connected(h: &mut Harness) -> Peer {
        h.state.config.general.panel = true;
        let (mut peer, fd) = Peer::pair().unwrap();
        peer.set_timeout(Duration::from_secs(10));
        h.state.attach_for_test(fd, None);
        assert!(matches!(peer.recv::<ToHelper>().unwrap().0, ToHelper::Hello(_)));
        let hello = ToSkarn::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4242,
            version: "0.1.0 (test)".into(),
            services: vec![Service::Clipboard],
        });
        peer.send(&hello, Vec::new()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !h.state.panel.core.connected() {
            assert!(Instant::now() < deadline, "timed out waiting for the handshake");
            turn(h);
            std::thread::sleep(Duration::from_millis(1));
        }
        peer
    }

    /// What Skarn sent the peer, as far as it is there, after a turn.
    fn received(h: &mut Harness, peer: &mut Peer) -> Vec<(ToHelper, Vec<OwnedFd>)> {
        turn(h);
        std::iter::from_fn(|| peer.try_recv::<ToHelper>().unwrap()).collect()
    }

    /// The clipboard messages among what Skarn sent.
    fn clipboard_messages(h: &mut Harness, peer: &mut Peer) -> Vec<(ToHelper, Vec<OwnedFd>)> {
        received(h, peer)
            .into_iter()
            .filter(|(message, _)| {
                matches!(
                    message,
                    ToHelper::ClipboardOffered { .. } | ToHelper::ClipboardData { .. } | ToHelper::ClipboardCleared
                )
            })
            .collect()
    }

    /// The one offer Skarn sent: its serial, its mime types and its source.
    fn offer(h: &mut Harness, peer: &mut Peer) -> (u64, Vec<String>, ClipSource) {
        let mut messages = clipboard_messages(h, peer);
        let kinds: Vec<&ToHelper> = messages.iter().map(|(message, _)| message).collect();
        assert_eq!(messages.len(), 1, "one offer: {kinds:?}");
        match messages.remove(0) {
            (
                ToHelper::ClipboardOffered {
                    serial,
                    mime_types,
                    source,
                },
                fds,
            ) => {
                assert!(fds.is_empty());
                (serial, mime_types, source)
            }
            (other, _) => panic!("{other:?} instead of an offer"),
        }
    }

    /// The helper wants `mime_type` of the offer `serial`: the pipe's read end Skarn hands over,
    /// if it does.
    fn want(h: &mut Harness, peer: &mut Peer, serial: u64, mime_type: &str) -> Option<OwnedFd> {
        let want = ToSkarn::ClipboardWant {
            serial,
            mime_type: mime_type.into(),
        };
        peer.send(&want, Vec::new()).unwrap();
        let mut messages = clipboard_messages(h, peer);
        match messages.pop() {
            None => None,
            Some((
                ToHelper::ClipboardData {
                    serial: data,
                    mime_type: what,
                },
                mut fds,
            )) => {
                assert!(messages.is_empty());
                assert_eq!((data, what.as_str()), (serial, mime_type));
                assert_eq!(fds.len(), 1);
                fds.pop()
            }
            Some((other, _)) => panic!("{other:?} instead of the data"),
        }
    }

    /*
     * Pipes
     */

    /// Reads what is there; `None` at EOF.
    fn read_available(fd: BorrowedFd<'_>, into: &mut Vec<u8>) -> Option<usize> {
        let mut buffer = [0u8; 16 << 10];
        let mut total = 0;
        loop {
            match rustix::io::read(fd, &mut buffer) {
                Ok(0) => return None,
                Ok(read) => {
                    into.extend_from_slice(&buffer[..read]);
                    total += read;
                }
                Err(Errno::AGAIN) => return Some(total),
                Err(Errno::INTR) => {}
                Err(err) => panic!("read: {err}"),
            }
        }
    }

    /// Reads `fd` to its end while the compositor and `clients` run. Other tests of this binary
    /// start processes, whose fork briefly copies every fd: an end may take a moment to show.
    fn read_to_end(h: &mut Harness, clients: &mut [&mut TestClient], fd: &OwnedFd) -> Vec<u8> {
        rustix::fs::fcntl_setfl(fd, OFlags::NONBLOCK).unwrap();
        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            h.dispatch();
            for client in clients.iter_mut() {
                client.pump();
            }
            if read_available(fd.as_fd(), &mut received).is_none() {
                return received;
            }
            assert!(
                Instant::now() < deadline,
                "no end of the pipe ({} bytes)",
                received.len()
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// How many of this process's fds are ends of the pipe `fd` is one of.
    fn pipe_ends(fd: &OwnedFd) -> usize {
        let inode = rustix::fs::fstat(fd).unwrap().st_ino;
        let name = format!("pipe:[{inode}]");
        std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
            .filter(|target| target.as_os_str() == name.as_str())
            .count()
    }

    /*
     * The clients
     */

    /// What a client received.
    #[derive(Default)]
    struct Seen {
        globals: Vec<(u32, String)>,
        syncs: usize,
        /// The bytes each of the client's sources serves.
        sources: HashMap<ObjectId, Vec<u8>>,
        /// The mime types of each data-control offer, and the clipboard's.
        mime_types: HashMap<ObjectId, Vec<String>>,
        selection: Option<ExtDataControlOfferV1>,
    }

    impl Seen {
        fn send(&mut self, source: ObjectId, fd: OwnedFd) {
            let bytes = self.sources.get(&source).expect("a source of this client");
            rustix::io::write(&fd, bytes).unwrap();
        }
    }

    impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
        fn event(
            seen: &mut Self,
            _: &WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { name, interface, .. } = event {
                seen.globals.push((name, interface));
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

    impl wayland_client::Dispatch<XdgWmBase, ()> for Seen {
        fn event(
            _: &mut Self,
            wm_base: &XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm_base.pong(serial);
            }
        }
    }

    impl wayland_client::Dispatch<XdgSurface, ()> for Seen {
        fn event(
            _: &mut Self,
            surface: &XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                surface.ack_configure(serial);
            }
        }
    }

    impl wayland_client::Dispatch<WlDataDevice, ()> for Seen {
        fn event(
            _: &mut Self,
            _: &WlDataDevice,
            _: wl_data_device::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }

        event_created_child!(Seen, WlDataDevice, [wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ())]);
    }

    impl wayland_client::Dispatch<WlDataSource, ()> for Seen {
        fn event(
            seen: &mut Self,
            source: &WlDataSource,
            event: wl_data_source::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_data_source::Event::Send { fd, .. } = event {
                seen.send(source.id(), fd);
            }
        }
    }

    impl wayland_client::Dispatch<ExtDataControlDeviceV1, ()> for Seen {
        fn event(
            seen: &mut Self,
            _: &ExtDataControlDeviceV1,
            event: ext_data_control_device_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                ext_data_control_device_v1::Event::DataOffer { id } => {
                    seen.mime_types.insert(id.id(), Vec::new());
                }
                ext_data_control_device_v1::Event::Selection { id } => seen.selection = id,
                _ => {}
            }
        }

        event_created_child!(Seen, ExtDataControlDeviceV1, [
            ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ())
        ]);
    }

    impl wayland_client::Dispatch<ExtDataControlOfferV1, ()> for Seen {
        fn event(
            seen: &mut Self,
            offer: &ExtDataControlOfferV1,
            event: ext_data_control_offer_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
                seen.mime_types.entry(offer.id()).or_default().push(mime_type);
            }
        }
    }

    impl wayland_client::Dispatch<ExtDataControlSourceV1, ()> for Seen {
        fn event(
            seen: &mut Self,
            source: &ExtDataControlSourceV1,
            event: ext_data_control_source_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let ext_data_control_source_v1::Event::Send { fd, .. } = event {
                seen.send(source.id(), fd);
            }
        }
    }

    impl wayland_client::Dispatch<ZwlrDataControlDeviceV1, ()> for Seen {
        fn event(
            _: &mut Self,
            _: &ZwlrDataControlDeviceV1,
            _: zwlr_data_control_device_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }

        event_created_child!(Seen, ZwlrDataControlDeviceV1, [
            zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ())
        ]);
    }

    impl wayland_client::Dispatch<ZwlrDataControlSourceV1, ()> for Seen {
        fn event(
            seen: &mut Self,
            source: &ZwlrDataControlSourceV1,
            event: zwlr_data_control_source_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let zwlr_data_control_source_v1::Event::Send { fd, .. } = event {
                seen.send(source.id(), fd);
            }
        }
    }

    delegate_noop!(Seen: WlCompositor);
    delegate_noop!(Seen: ignore WlSurface);
    delegate_noop!(Seen: ignore WlSeat);
    delegate_noop!(Seen: ignore WlShm);
    delegate_noop!(Seen: WlShmPool);
    delegate_noop!(Seen: ignore WlBuffer);
    delegate_noop!(Seen: ignore XdgToplevel);
    delegate_noop!(Seen: WlDataDeviceManager);
    delegate_noop!(Seen: ignore WlDataOffer);
    delegate_noop!(Seen: ExtDataControlManagerV1);
    delegate_noop!(Seen: ZwlrDataControlManagerV1);
    delegate_noop!(Seen: ignore ZwlrDataControlOfferV1);

    /// A window's objects, kept alive for the test's length.
    struct Toplevel {
        _surface: WlSurface,
        _xdg_surface: XdgSurface,
        _toplevel: XdgToplevel,
        _buffer: WlBuffer,
    }

    /// A client with a seat, a data device and both data-control devices.
    struct TestClient {
        conn: Connection,
        queue: EventQueue<Seen>,
        qh: QueueHandle<Seen>,
        seen: Seen,
        compositor: WlCompositor,
        wm_base: XdgWmBase,
        shm: WlShm,
        data_manager: WlDataDeviceManager,
        data_device: WlDataDevice,
        ext: (ExtDataControlManagerV1, ExtDataControlDeviceV1),
        wlr: (ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1),
        windows: Vec<Toplevel>,
    }

    impl TestClient {
        fn connect(h: &mut Harness) -> TestClient {
            let (server, client) = UnixStream::pair().unwrap();
            h.state.accept_client(server, ClientRole::Regular);
            let conn = Connection::from_socket(client).unwrap();
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let registry = conn.display().get_registry(&qh, ());
            let mut seen = Seen::default();
            sync(h, &conn, &mut queue, &mut seen);
            let name = |interface: &str| {
                seen.globals
                    .iter()
                    .find(|(_, other)| other == interface)
                    .unwrap_or_else(|| panic!("{interface} is not listed"))
                    .0
            };
            let seat: WlSeat = registry.bind(name("wl_seat"), 5, &qh, ());
            let data_manager: WlDataDeviceManager = registry.bind(name("wl_data_device_manager"), 3, &qh, ());
            let ext: ExtDataControlManagerV1 = registry.bind(name("ext_data_control_manager_v1"), 1, &qh, ());
            let wlr: ZwlrDataControlManagerV1 = registry.bind(name("zwlr_data_control_manager_v1"), 2, &qh, ());
            let mut client = TestClient {
                compositor: registry.bind(name("wl_compositor"), 4, &qh, ()),
                wm_base: registry.bind(name("xdg_wm_base"), 1, &qh, ()),
                shm: registry.bind(name("wl_shm"), 1, &qh, ()),
                data_device: data_manager.get_data_device(&seat, &qh, ()),
                data_manager,
                ext: (ext.clone(), ext.get_data_device(&seat, &qh, ())),
                wlr: (wlr.clone(), wlr.get_data_device(&seat, &qh, ())),
                conn,
                queue,
                qh,
                seen,
                windows: Vec::new(),
            };
            client.sync(h);
            client
        }

        fn sync(&mut self, h: &mut Harness) {
            sync(h, &self.conn, &mut self.queue, &mut self.seen);
        }

        /// Reads and dispatches what arrived, without waiting.
        fn pump(&mut self) {
            let _ = self.conn.flush();
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            self.queue.dispatch_pending(&mut self.seen).unwrap();
            let _ = self.conn.flush();
        }

        /// A toplevel of `app_id`, drawn, and given the keyboard focus.
        fn window(&mut self, h: &mut Harness, app_id: &str) {
            let surface = self.compositor.create_surface(&self.qh, ());
            let xdg_surface = self.wm_base.get_xdg_surface(&surface, &self.qh, ());
            let toplevel = xdg_surface.get_toplevel(&self.qh, ());
            toplevel.set_app_id(app_id.into());
            surface.commit();
            self.sync(h);
            let (width, height) = (64, 48);
            let fd = rustix::fs::memfd_create("skarn-test-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
            rustix::fs::ftruncate(&fd, (width * height * 4) as u64).unwrap();
            let pool = self.shm.create_pool(fd.as_fd(), width * height * 4, &self.qh, ());
            let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
            pool.destroy();
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, width, height);
            surface.commit();
            self.sync(h);
            let window = h
                .state
                .space
                .elements()
                .find(|window| crate::window::app_id(window) == app_id)
                .cloned()
                .expect("the window is mapped");
            h.state.focus_window(&window, SERIAL_COUNTER.next_serial());
            self.sync(h);
            self.windows.push(Toplevel {
                _surface: surface,
                _xdg_surface: xdg_surface,
                _toplevel: toplevel,
                _buffer: buffer,
            });
        }

        /// Sets the clipboard through `wl_data_device` to `bytes` as `mime_types`.
        fn copy(&mut self, h: &mut Harness, mime_types: &[&str], bytes: &[u8]) {
            let source = self.data_manager.create_data_source(&self.qh, ());
            for mime in mime_types {
                source.offer(mime.to_string());
            }
            self.data_device
                .set_selection(Some(&source), SERIAL_COUNTER.next_serial().into());
            self.seen.sources.insert(source.id(), bytes.to_vec());
            self.sync(h);
        }

        /// Sets the clipboard (`primary`: the primary selection) through ext-data-control.
        fn ext_copy(&mut self, h: &mut Harness, primary: bool, mime_types: &[&str], bytes: &[u8]) {
            let source = self.ext.0.create_data_source(&self.qh, ());
            for mime in mime_types {
                source.offer(mime.to_string());
            }
            match primary {
                true => self.ext.1.set_primary_selection(Some(&source)),
                false => self.ext.1.set_selection(Some(&source)),
            }
            self.seen.sources.insert(source.id(), bytes.to_vec());
            self.sync(h);
        }

        /// Sets the clipboard through wlr-data-control.
        fn wlr_copy(&mut self, h: &mut Harness, mime_types: &[&str], bytes: &[u8]) {
            let source = self.wlr.0.create_data_source(&self.qh, ());
            for mime in mime_types {
                source.offer(mime.to_string());
            }
            self.wlr.1.set_selection(Some(&source));
            self.seen.sources.insert(source.id(), bytes.to_vec());
            self.sync(h);
        }

        /// The mime types of the clipboard as ext-data-control shows it.
        fn offered(&self) -> Option<Vec<String>> {
            let offer = self.seen.selection.as_ref()?;
            Some(self.seen.mime_types.get(&offer.id()).cloned().unwrap_or_default())
        }

        /// Reads the clipboard as `mime_type` through ext-data-control.
        fn read(&mut self, h: &mut Harness, mime_type: &str) -> Vec<u8> {
            let offer = self.seen.selection.clone().expect("a clipboard");
            let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
            offer.receive(mime_type.into(), write.as_fd());
            drop(write);
            let _ = self.conn.flush();
            read_to_end(h, &mut [self], &read)
        }
    }

    /// Sends what `conn` queued and returns once the compositor answered everything.
    fn sync(h: &mut Harness, conn: &Connection, queue: &mut EventQueue<Seen>, seen: &mut Seen) {
        let syncs = seen.syncs;
        let _callback = conn.display().sync(&queue.handle(), ());
        for _ in 0..16 {
            conn.flush().unwrap();
            h.dispatch();
            queue.blocking_dispatch(seen).unwrap();
            if seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A harness with an output, and a peer in the helper's place.
    fn setup() -> Option<(Harness, Peer)> {
        let mut h = Harness::new()?;
        h.add_output("A", (1280, 720), (0, 0));
        let mut peer = connected(&mut h);
        received(&mut h, &mut peer);
        Some((h, peer))
    }

    /*
     * The tests
     */

    #[test]
    fn a_wayland_sources_bytes_reach_the_helper_through_a_pipe_skarn_does_not_keep() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let mut app = TestClient::connect(&mut h);
        app.window(&mut h, "org.example.Editor");
        app.copy(&mut h, &[UTF8, "text/plain"], b"copied in an editor");

        let (serial, mime_types, source) = offer(&mut h, &mut peer);
        assert_eq!(mime_types, [UTF8, "text/plain"]);
        assert_eq!(source.app_id.as_deref(), Some("org.example.Editor"));
        assert_eq!(source.pid, Some(std::process::id()), "the client runs in this process");
        assert!(!source.sandboxed && !source.x11);

        let read = want(&mut h, &mut peer, serial, UTF8).expect("a pipe");
        assert_eq!(read_to_end(&mut h, &mut [&mut app], &read), b"copied in an editor");
        assert_eq!(pipe_ends(&read), 1, "only the helper's read end is left");
    }

    #[test]
    fn data_control_selections_are_fed_but_never_the_primary_selection() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        // A clipboard manager without windows, while another app has the focus.
        let mut app = TestClient::connect(&mut h);
        app.window(&mut h, "org.example.Editor");
        let mut manager = TestClient::connect(&mut h);

        manager.ext_copy(&mut h, false, &[UTF8], b"from ext");
        let (serial, mime_types, source) = offer(&mut h, &mut peer);
        assert_eq!(mime_types, [UTF8]);
        assert_eq!(source.app_id, None, "the setter, not the focused app");
        assert_eq!(source.pid, Some(std::process::id()));
        let read = want(&mut h, &mut peer, serial, UTF8).unwrap();
        assert_eq!(read_to_end(&mut h, &mut [&mut manager], &read), b"from ext");

        manager.wlr_copy(&mut h, &[UTF8], b"from wlr");
        let (serial, _, _) = offer(&mut h, &mut peer);
        let read = want(&mut h, &mut peer, serial, UTF8).unwrap();
        assert_eq!(read_to_end(&mut h, &mut [&mut manager], &read), b"from wlr");

        manager.ext_copy(&mut h, true, &[UTF8], b"primary");
        assert!(
            clipboard_messages(&mut h, &mut peer).is_empty(),
            "the primary selection is not recorded"
        );
    }

    #[test]
    fn a_password_managers_secret_is_never_offered() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let mut app = TestClient::connect(&mut h);
        app.window(&mut h, "org.example.Vault");
        app.copy(&mut h, &[UTF8, PASSWORD_HINT], b"hunter2");
        assert!(clipboard_messages(&mut h, &mut peer).is_empty());

        // The same app's next, ordinary copy is.
        app.copy(&mut h, &[UTF8], b"a user name");
        let (_, mime_types, _) = offer(&mut h, &mut peer);
        assert_eq!(mime_types, [UTF8]);
    }

    #[test]
    fn an_ignored_apps_selection_is_not_offered() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        h.state.panel.config.clipboard.ignore_apps = vec!["ORG.example.Editor".into()];
        let mut app = TestClient::connect(&mut h);
        app.window(&mut h, "org.example.Editor");
        app.copy(&mut h, &[UTF8], b"not for the history");
        assert!(clipboard_messages(&mut h, &mut peer).is_empty());

        let mut other = TestClient::connect(&mut h);
        other.window(&mut h, "org.example.Other");
        other.copy(&mut h, &[UTF8], b"for the history");
        let (_, _, source) = offer(&mut h, &mut peer);
        assert_eq!(source.app_id.as_deref(), Some("org.example.Other"));
    }

    #[test]
    fn a_stale_or_second_want_is_dropped() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        assert!(h.state.panel_copy_text("one"));
        let (first, _, source) = offer(&mut h, &mut peer);
        assert_eq!(source, ClipSource::default(), "Skarn's own");
        assert!(h.state.panel_copy_text("two"));
        let (second, mime_types, _) = offer(&mut h, &mut peer);
        assert!(second > first);
        assert_eq!(mime_types, TEXT_MIME_TYPES);

        assert!(want(&mut h, &mut peer, first, UTF8).is_none(), "the selection changed");
        assert!(want(&mut h, &mut peer, second, "image/png").is_none(), "not offered");
        // The offer stands until a want of a type it has.
        let read = want(&mut h, &mut peer, second, UTF8).expect("the current one");
        assert_eq!(read_to_end(&mut h, &mut [], &read), b"two");
        assert!(want(&mut h, &mut peer, second, UTF8).is_none(), "one want per offer");
    }

    #[test]
    fn a_restored_entry_is_readable_through_data_control_and_not_fed_back() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let mut manager = TestClient::connect(&mut h);
        let req = h.state.panel_clipboard_restore(ClipId(7)).unwrap();
        let sent = received(&mut h, &mut peer);
        assert!(sent.iter().any(|(message, _)| matches!(
            message,
            ToHelper::Request { req: sent, body: Req::ClipboardRestore { entry: ClipId(7) } } if *sent == req
        )));

        let entries: Vec<String> = TEXT_MIME_TYPES.iter().map(|mime| mime.to_string()).collect();
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![entries.clone()],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(b"from the history").unwrap()])
            .unwrap();
        assert!(clipboard_messages(&mut h, &mut peer).is_empty(), "not offered back");
        let owned = h
            .state
            .owned_selection(SelectionTarget::Clipboard)
            .expect("Skarn owns it");
        assert_eq!(owned.mime_types(), entries);
        let (_, events) = h.state.panel_take_heard();
        assert!(events.iter().any(|event| matches!(
            event,
            PanelEvent::Reply {
                target: ReplyTarget::ClipboardRestore { entry: ClipId(7) },
                result: Ok(_)
            }
        )));

        manager.sync(&mut h);
        assert_eq!(manager.offered(), Some(entries));
        assert_eq!(manager.read(&mut h, UTF8), b"from the history");

        // A copy after it is offered, as usual.
        assert!(h.state.panel_copy_text("next"));
        offer(&mut h, &mut peer);
    }

    #[test]
    fn a_large_restore_is_copied_off_the_main_thread() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let req = h.state.panel_clipboard_restore(ClipId(1)).unwrap();
        let big = vec![7u8; INLINE_COPY as usize + 1];
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".into()]],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(&big).unwrap()]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.state.owned_selection(SelectionTarget::Clipboard).is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for the copy");
            h.event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut h.state)
                .unwrap();
            h.state.panel_refresh();
        }
        let owned = h.state.owned_selection(SelectionTarget::Clipboard).unwrap();
        assert_eq!(owned.bytes("image/png").map(|bytes| bytes.len()), Some(big.len()));
        assert_eq!(h.state.panel.core.images.copy_threads, ["skarn-panel-img"]);
        assert!(clipboard_messages(&mut h, &mut peer).is_empty());
    }

    #[test]
    fn a_restore_overtaken_by_a_new_selection_is_not_put_back() {
        let Some((mut h, peer)) = setup() else {
            return;
        };
        let req = h.state.panel_clipboard_restore(ClipId(1)).unwrap();
        let big = vec![7u8; INLINE_COPY as usize + 1];
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".into()]],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(&big).unwrap()]).unwrap();
        turn(&mut h);
        // The user copies while the worker copies.
        assert!(h.state.panel_copy_text("newer"));
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.state.panel.core.images.copy_threads.is_empty() {
            assert!(Instant::now() < deadline, "timed out waiting for the copy");
            h.event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut h.state)
                .unwrap();
        }
        let owned = h.state.owned_selection(SelectionTarget::Clipboard).unwrap();
        assert!(owned.bytes(UTF8).is_some(), "the newer selection stays");
        assert!(owned.bytes("image/png").is_none());
    }

    #[test]
    fn an_unsealed_restore_breaks_the_protocol() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let req = h.state.panel_clipboard_restore(ClipId(1)).unwrap();
        let unsealed = rustix::fs::memfd_create("unsealed", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec![UTF8.into()]],
            }),
        };
        peer.send(&reply, vec![unsealed]).unwrap();
        turn(&mut h);
        assert!(peer.wait_closed().is_ok(), "the link is closed");
        assert!(h.state.owned_selection(SelectionTarget::Clipboard).is_none());
    }

    #[test]
    fn an_x11_selection_is_offered_as_an_x_clients() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let owner = ClipboardOwner::X11 {
            mime_types: vec!["UTF8_STRING".into(), "TARGETS".into()],
        };
        h.state.on_clipboard_changed(&owner);
        let (serial, mime_types, source) = offer(&mut h, &mut peer);
        assert_eq!(mime_types, ["UTF8_STRING", "TARGETS"]);
        assert!(source.x11);
        assert_eq!(source.app_id, None, "no X11 window has the focus");
        // Without XWayland, the pipe just ends.
        let read = want(&mut h, &mut peer, serial, "UTF8_STRING").unwrap();
        assert!(read_to_end(&mut h, &mut [], &read).is_empty());

        h.state.on_clipboard_changed(&ClipboardOwner::None);
        let messages = clipboard_messages(&mut h, &mut peer);
        assert!(matches!(messages.as_slice(), [(ToHelper::ClipboardCleared, _)]));
    }

    #[test]
    fn nothing_is_fed_while_the_panel_or_its_history_is_off() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        assert!(h.state.panel_copy_text("panel off"));
        assert_eq!(h.state.panel.core.clipboard.serial(), 0, "the body returned at once");

        h.add_output("A", (1280, 720), (0, 0));
        let mut peer = connected(&mut h);
        received(&mut h, &mut peer);
        h.state.panel.config.clipboard.enable = false;
        assert!(h.state.panel_copy_text("history off"));
        assert!(clipboard_messages(&mut h, &mut peer).is_empty());
    }

    #[test]
    fn the_filters() {
        let config = ClipboardConfig::default();
        let text = vec![UTF8.to_string()];
        let app = |app_id: &str| ClipSource {
            app_id: Some(app_id.into()),
            ..ClipSource::default()
        };
        assert!(recordable(&text, &ClipSource::default(), &config));
        assert!(recordable(&text, &app("org.example.Editor"), &config));
        assert!(
            !recordable(&text, &app("org.keepassxc.KeePassXC"), &config),
            "the default"
        );
        assert!(!recordable(&text, &app("org.KeePassXC.keepassxc"), &config), "any case");
        let hinted = vec![UTF8.to_string(), "X-KDE-passwordManagerHint".to_string()];
        assert!(!recordable(&hinted, &ClipSource::default(), &config));

        let sandboxed = ClipSource {
            sandboxed: true,
            ..ClipSource::default()
        };
        assert!(recordable(&text, &sandboxed, &config), "recorded by default");
        let strict = ClipboardConfig {
            record_sandboxed: false,
            ..ClipboardConfig::default()
        };
        assert!(!recordable(&text, &sandboxed, &strict));
        assert!(recordable(&text, &ClipSource::default(), &strict));
    }

    #[test]
    fn offers_keep_within_the_bounds_and_keep_what_is_recorded() {
        let mut mime_types: Vec<String> = (0..100).map(|index| format!("application/x-{index}")).collect();
        mime_types.push("image/png".into());
        mime_types.push(format!("text/{}", "x".repeat(bounds::STRING)));
        mime_types.push(UTF8.into());
        mime_types.push(String::new());
        let offered = offerable(mime_types);
        assert_eq!(offered.len(), bounds::MIME_TYPES);
        assert_eq!(&offered[..2], ["image/png", UTF8]);
        assert!(offered
            .iter()
            .all(|mime| !mime.is_empty() && mime.len() <= bounds::STRING));
    }

    /*
     * The IPC's clipboard methods (src/ipc/clipboard.rs)
     */

    use serde_json::{json, Value};
    use skarn_ipc::{
        model::ClipboardKind,
        request::{ClipboardEntryParams, ClipboardHistoryParams, ClipboardSetParams},
        wire::ReplyResult,
        ErrorCode,
    };
    use skarn_panel_proto::{
        common::IconRef,
        panel::{ClipEntry, ClipKind, Domain, Failure, FileItem, Object},
    };

    use crate::ipc::{server::Handled, ConnId};

    fn text_entry(id: u64, text: &str, app: Option<&str>) -> ClipEntry {
        ClipEntry {
            id: ClipId(id),
            kind: ClipKind::Text {
                preview: text.into(),
                bytes: text.len() as u64,
            },
            search_text: text.to_lowercase(),
            copied_unix_ms: 1_700_000_000_000 + id as i64,
            source_app: app.map(str::to_owned),
        }
    }

    fn files_entry(id: u64, paths: &[&str], more: u32) -> ClipEntry {
        ClipEntry {
            id: ClipId(id),
            kind: ClipKind::Files {
                items: paths
                    .iter()
                    .map(|path| FileItem {
                        name: path.rsplit('/').next().unwrap().into(),
                        path: (*path).into(),
                        icon: IconRef::Name("text-plain".into()),
                        exists: true,
                        thumb: None,
                    })
                    .collect(),
                more,
            },
            search_text: paths.join(" ").to_lowercase(),
            copied_unix_ms: 1_700_000_000_000 + id as i64,
            source_app: Some("org.kde.dolphin".into()),
        }
    }

    fn image_entry(id: u64) -> ClipEntry {
        ClipEntry {
            id: ClipId(id),
            kind: ClipKind::Image {
                thumb: None,
                width: 640,
                height: 480,
                mime: "image/png".into(),
                bytes: 4096,
            },
            search_text: String::new(),
            copied_unix_ms: 1_700_000_000_000 + id as i64,
            source_app: Some("org.gimp.GIMP".into()),
        }
    }

    /// The helper publishes the whole clipboard domain.
    fn publish(h: &mut Harness, peer: &mut Peer, seq: u64, entries: Vec<ClipEntry>) {
        let mut messages = vec![ToSkarn::Snapshot {
            domain: Domain::Clipboard,
        }];
        messages.extend(entries.into_iter().map(|entry| ToSkarn::Upsert(Object::ClipEntry(entry))));
        messages.push(ToSkarn::Done { seq });
        for message in &messages {
            peer.send(message, Vec::new()).unwrap();
        }
        received(h, peer);
    }

    /// The history of the tests: a text, a file list, a picture, a link and a long text.
    fn history() -> Vec<ClipEntry> {
        vec![
            text_entry(1, "hello world", Some("org.example.Editor")),
            files_entry(2, &["/home/u/a.txt", "/home/u/b.txt"], 3),
            image_entry(3),
            ClipEntry {
                id: ClipId(4),
                kind: ClipKind::Link {
                    url: "https://example.org/".into(),
                },
                search_text: "https://example.org/".into(),
                copied_unix_ms: 1_700_000_000_004,
                source_app: None,
            },
            text_entry(5, &"x".repeat(1000), None),
        ]
    }

    /// The reply of a request, running the compositor until it is there.
    fn ipc_answer(h: &mut Harness, peer: &mut Peer, handled: Handled) -> Result<Value, skarn_ipc::ErrorBody> {
        let job = match handled {
            Handled::Done(result) => return result,
            Handled::Pending(job) => job,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(reply) = h.state.ipc.jobs.get(&job).and_then(|entry| entry.early.clone()) {
                return match reply.result {
                    ReplyResult::Ok(value) => Ok(value),
                    ReplyResult::Error(error) => Err(error),
                };
            }
            assert!(Instant::now() < deadline, "the request was never answered");
            received(h, peer);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The last request of the helper that Skarn sent, with its id.
    fn helper_request(h: &mut Harness, peer: &mut Peer) -> (skarn_panel_proto::panel::ReqId, Req) {
        let sent = received(h, peer);
        sent.into_iter()
            .rev()
            .find_map(|(message, _)| match message {
                ToHelper::Request { req, body } => Some((req, body)),
                _ => None,
            })
            .expect("a request for the helper")
    }

    fn history_params(json: Value) -> ClipboardHistoryParams {
        serde_json::from_value(json).unwrap()
    }

    fn entry_ids(reply: &Value) -> Vec<u64> {
        reply["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn the_history_lists_newest_first_with_previews_paths_and_pages() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let reply = h.state.ipc_clipboard_history(&history_params(json!({}))).unwrap();
        assert_eq!(entry_ids(&reply), [5, 4, 3, 2, 1], "newest first");
        assert_eq!((reply["total"].as_u64(), reply["offset"].as_u64()), (Some(5), Some(0)));
        let entries = reply["entries"].as_array().unwrap();
        // The long text is previewed in 256 characters, and its size is the whole.
        assert_eq!(entries[0]["preview"].as_str().unwrap().chars().count(), 256);
        assert_eq!(entries[0]["bytes"], 1000);
        assert_eq!(entries[0]["kind"], "text");
        assert_eq!(entries[0]["mime"], "text/plain;charset=utf-8");
        assert_eq!(entries[1]["kind"], "link");
        assert_eq!(entries[1]["preview"], "https://example.org/");
        // A picture: size in pixels and bytes, no pixels and no preview.
        assert_eq!(entries[2]["kind"], "image");
        assert_eq!(entries[2]["width"], 640);
        assert_eq!(entries[2]["height"], 480);
        assert_eq!(entries[2]["preview"], Value::Null);
        assert_eq!(entries[2]["mime"], "image/png");
        // Files: the paths known, and how many there are.
        assert_eq!(entries[3]["kind"], "files");
        assert_eq!(entries[3]["files"], json!(["/home/u/a.txt", "/home/u/b.txt"]));
        assert_eq!(entries[3]["count"], 5);
        assert_eq!(entries[3]["app_id"], "org.kde.dolphin");
        assert_eq!(entries[4]["app_id"], "org.example.Editor");
        assert_eq!(entries[4]["copied_unix_ms"], 1_700_000_000_001i64);

        // Paging.
        let page = h
            .state
            .ipc_clipboard_history(&history_params(json!({"limit": 2, "offset": 1})))
            .unwrap();
        assert_eq!(entry_ids(&page), [4, 3]);
        assert_eq!((page["total"].as_u64(), page["offset"].as_u64()), (Some(5), Some(1)));
        let past = h.state.ipc_clipboard_history(&history_params(json!({"offset": 9}))).unwrap();
        assert_eq!((entry_ids(&past), past["total"].as_u64()), (vec![], Some(5)));
    }

    #[test]
    fn the_history_filters_by_kind_and_text() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let ids = |h: &mut Harness, params: Value| -> (Vec<u64>, u64) {
            let reply = h.state.ipc_clipboard_history(&history_params(params)).unwrap();
            (entry_ids(&reply), reply["total"].as_u64().unwrap())
        };
        assert_eq!(ids(&mut h, json!({"kind": "files"})), (vec![2], 1));
        assert_eq!(ids(&mut h, json!({"kind": "image"})), (vec![3], 1));
        assert_eq!(ids(&mut h, json!({"kind": "colour"})), (vec![], 0));
        assert_eq!(ids(&mut h, json!({"text": "HELLO"})), (vec![1], 1), "without regard to case");
        assert_eq!(ids(&mut h, json!({"text": "b.txt"})), (vec![2], 1), "paths too");
        assert_eq!(ids(&mut h, json!({"text": "gimp"})), (vec![3], 1), "the application too");
        // "x" is in the long text and in the editor's name (example).
        assert_eq!(ids(&mut h, json!({"text": "x", "kind": "text", "limit": 1})), (vec![5], 2));
        // The filter applies before the page.
        assert_eq!(ids(&mut h, json!({"kind": "text", "limit": 1, "offset": 1})), (vec![1], 2));
    }

    #[test]
    fn bad_history_params_are_invalid_params() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        for params in [json!({"limit": 0}), json!({"limit": 501}), json!({"text": "x".repeat(257)})] {
            let error = h.state.ipc_clipboard_history(&history_params(params)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidParams);
        }
        assert!(serde_json::from_value::<ClipboardHistoryParams>(json!({"bogus": 1})).is_err());
    }

    #[test]
    fn without_the_panel_or_its_history_there_is_none() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        // [general] panel = false: the store lives in the helper.
        let error = h
            .state
            .ipc_clipboard_history(&ClipboardHistoryParams::default())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(error.data.as_ref().unwrap()["feature"], "clipboard-history");
        assert!(error.data.as_ref().unwrap()["reason"].as_str().unwrap().contains("panel"));
        assert!(!h.state.ipc_clipboard_enabled());
        let entry = ClipboardEntryParams {
            id: 1,
            mime: None,
            fd: false,
        };
        for handled in [
            h.state.ipc_clipboard_entry(ConnId(1), &entry, None),
            h.state.ipc_clipboard_copy(ConnId(1), 1),
            h.state.ipc_clipboard_delete(ConnId(1), 1),
            h.state.ipc_clipboard_clear(ConnId(1)),
        ] {
            let Handled::Done(Err(error)) = handled else {
                panic!("answered at once");
            };
            assert_eq!(error.code, ErrorCode::Unsupported);
            assert_eq!(error.data.as_ref().unwrap()["feature"], "clipboard-history");
        }
        // The text is another matter: Skarn owns the clipboard itself.
        h.state
            .ipc_clipboard_set(&ClipboardSetParams {
                text: "no panel needed".into(),
            })
            .unwrap();
        assert!(h.state.owned_selection(SelectionTarget::Clipboard).is_some());

        h.add_output("A", (1280, 720), (0, 0));
        let mut peer = connected(&mut h);
        received(&mut h, &mut peer);
        assert!(h.state.ipc_clipboard_enabled());
        h.state.panel.config.clipboard.enable = false;
        let error = h
            .state
            .ipc_clipboard_history(&ClipboardHistoryParams::default())
            .unwrap_err();
        assert!(error.data.as_ref().unwrap()["reason"].as_str().unwrap().contains("enable"));
        assert!(!h.state.ipc_clipboard_enabled());
    }

    #[test]
    fn an_unknown_entry_is_no_such_clipboard_entry() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let entry = ClipboardEntryParams {
            id: 99,
            mime: None,
            fd: false,
        };
        for handled in [
            h.state.ipc_clipboard_entry(ConnId(1), &entry, None),
            h.state.ipc_clipboard_copy(ConnId(1), 99),
            h.state.ipc_clipboard_delete(ConnId(1), 99),
        ] {
            let Handled::Done(Err(error)) = handled else {
                panic!("answered at once");
            };
            assert_eq!(error.code, ErrorCode::NoSuchClipboardEntry);
            assert_eq!(error.data.unwrap()["id"], 99);
        }
    }

    #[test]
    fn a_texts_content_comes_inline_and_nothing_else_changes() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let params = ClipboardEntryParams {
            id: 1,
            mime: None,
            fd: false,
        };
        let handled = h.state.ipc_clipboard_entry(ConnId(1), &params, None);
        assert!(matches!(handled, Handled::Pending(_)));
        let (req, body) = helper_request(&mut h, &mut peer);
        assert_eq!(body, Req::ClipboardRead { entry: ClipId(1) }, "a read, not a restore");
        let forms = vec![TEXT_MIME_TYPES.iter().map(|mime| mime.to_string()).collect::<Vec<_>>()];
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent { entries: forms }),
        };
        peer.send(&reply, vec![sealed_memfd("hello world, in full".as_bytes()).unwrap()])
            .unwrap();
        let reply = ipc_answer(&mut h, &mut peer, handled).unwrap();
        assert_eq!(reply["text"], "hello world, in full");
        assert_eq!(reply["mime"], "text/plain;charset=utf-8");
        assert_eq!(reply["bytes"], 20);
        assert_eq!(reply["mimes"].as_array().unwrap().len(), TEXT_MIME_TYPES.len());
        assert_eq!(reply["entry"]["id"], 1);
        assert!(
            h.state.owned_selection(SelectionTarget::Clipboard).is_none(),
            "not put on the clipboard"
        );
    }

    #[test]
    fn a_file_list_has_two_forms_and_the_mime_picks_one() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let forms = vec![vec!["text/uri-list".to_string()], vec![UTF8.to_string()]];
        let ask = |h: &mut Harness, peer: &mut Peer, mime: Option<&str>| {
            let params = ClipboardEntryParams {
                id: 2,
                mime: mime.map(str::to_owned),
                fd: false,
            };
            let handled = h.state.ipc_clipboard_entry(ConnId(1), &params, None);
            let (req, _) = helper_request(h, peer);
            let reply = ToSkarn::Reply {
                req,
                result: Ok(Answer::ClipboardContent { entries: forms.clone() }),
            };
            let list = sealed_memfd(b"file:///home/u/a.txt\r\nfile:///home/u/b.txt\r\n").unwrap();
            let paths = sealed_memfd(b"/home/u/a.txt\n/home/u/b.txt\n").unwrap();
            peer.send(&reply, vec![list, paths]).unwrap();
            ipc_answer(h, peer, handled)
        };
        let main = ask(&mut h, &mut peer, None).unwrap();
        assert_eq!(main["mime"], "text/uri-list");
        assert!(main["text"].as_str().unwrap().starts_with("file:///home/u/a.txt"));
        assert_eq!(main["mimes"], json!(["text/uri-list", UTF8]));
        let plain = ask(&mut h, &mut peer, Some(UTF8)).unwrap();
        assert_eq!(plain["text"], "/home/u/a.txt\n/home/u/b.txt\n");
        let error = ask(&mut h, &mut peer, Some("image/png")).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert_eq!(error.data.unwrap()["field"], "params.mime");
    }

    #[test]
    fn a_picture_needs_an_fd_and_is_written_to_it_before_the_reply() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let params = ClipboardEntryParams {
            id: 3,
            mime: None,
            fd: false,
        };
        let Handled::Done(Err(error)) = h.state.ipc_clipboard_entry(ConnId(1), &params, None) else {
            panic!("refused at once");
        };
        assert_eq!(error.code, ErrorCode::InvalidParams);
        assert_eq!(error.data.unwrap()["field"], "params.fd");
        assert!(
            received(&mut h, &mut peer)
                .iter()
                .all(|(message, _)| !matches!(message, ToHelper::Request { .. })),
            "the helper is not asked"
        );

        let png = vec![0x89u8; (1 << 20) + 17];
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let params = ClipboardEntryParams { fd: true, ..params };
        let handled = h.state.ipc_clipboard_entry(ConnId(1), &params, Some(write));
        let (req, _) = helper_request(&mut h, &mut peer);
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".into()]],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(&png).unwrap()]).unwrap();
        // The reply waits for the whole write, which waits for the reader to drain the pipe.
        rustix::fs::fcntl_setfl(&read, OFlags::NONBLOCK).unwrap();
        let mut written = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while read_available(read.as_fd(), &mut written).is_some() {
            assert!(Instant::now() < deadline, "no end of the pipe ({} bytes)", written.len());
            turn(&mut h);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(written.len(), png.len());
        assert!(written == png);
        let reply = ipc_answer(&mut h, &mut peer, handled).unwrap();
        assert_eq!(reply["bytes"], png.len());
        assert_eq!(reply["text"], Value::Null);
        assert_eq!(reply["mime"], "image/png");
        assert_eq!(reply["entry"]["width"], 640);
    }

    #[test]
    fn text_over_a_mebibyte_needs_an_fd() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let params = ClipboardEntryParams {
            id: 5,
            mime: None,
            fd: false,
        };
        let handled = h.state.ipc_clipboard_entry(ConnId(1), &params, None);
        let (req, _) = helper_request(&mut h, &mut peer);
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec![UTF8.into()]],
            }),
        };
        let big = sealed_memfd(&vec![b'a'; ClipboardEntryParams::INLINE_MAX + 1]).unwrap();
        peer.send(&reply, vec![big]).unwrap();
        let error = ipc_answer(&mut h, &mut peer, handled).unwrap_err();
        assert_eq!(error.code, ErrorCode::TooLarge);
    }

    #[test]
    fn a_helper_that_lost_the_entry_is_no_such_entry() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let params = ClipboardEntryParams {
            id: 1,
            mime: None,
            fd: false,
        };
        let handled = h.state.ipc_clipboard_entry(ConnId(1), &params, None);
        let (req, _) = helper_request(&mut h, &mut peer);
        let gone = ToSkarn::Reply {
            req,
            result: Err(Failure::Gone),
        };
        peer.send(&gone, Vec::new()).unwrap();
        let error = ipc_answer(&mut h, &mut peer, handled).unwrap_err();
        assert_eq!(error.code, ErrorCode::NoSuchClipboardEntry);
        assert_eq!(error.data.unwrap()["id"], 1);
    }

    #[test]
    fn copying_an_entry_puts_it_on_the_clipboard_and_answers_when_it_is_there() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let mut manager = TestClient::connect(&mut h);
        publish(&mut h, &mut peer, 1, history());
        let handled = h.state.ipc_clipboard_copy(ConnId(1), 1);
        let (req, body) = helper_request(&mut h, &mut peer);
        assert_eq!(body, Req::ClipboardRestore { entry: ClipId(1) });
        let forms: Vec<String> = TEXT_MIME_TYPES.iter().map(|mime| mime.to_string()).collect();
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![forms.clone()],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(b"hello world").unwrap()]).unwrap();
        ipc_answer(&mut h, &mut peer, handled).unwrap();
        let owned = h.state.owned_selection(SelectionTarget::Clipboard).unwrap();
        assert_eq!(owned.mime_types(), forms);
        manager.sync(&mut h);
        assert_eq!(manager.read(&mut h, UTF8), b"hello world");
        assert!(clipboard_messages(&mut h, &mut peer).is_empty(), "not recorded again");
    }

    #[test]
    fn a_copy_overtaken_by_a_new_selection_is_cancelled() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let handled = h.state.ipc_clipboard_copy(ConnId(1), 3);
        let (req, _) = helper_request(&mut h, &mut peer);
        let big = vec![7u8; INLINE_COPY as usize + 1];
        let reply = ToSkarn::Reply {
            req,
            result: Ok(Answer::ClipboardContent {
                entries: vec![vec!["image/png".into()]],
            }),
        };
        peer.send(&reply, vec![sealed_memfd(&big).unwrap()]).unwrap();
        turn(&mut h);
        assert!(h.state.panel_copy_text("newer"));
        let error = ipc_answer(&mut h, &mut peer, handled).unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled);
        assert!(h
            .state
            .owned_selection(SelectionTarget::Clipboard)
            .unwrap()
            .bytes(UTF8)
            .is_some());
    }

    #[test]
    fn deleting_and_clearing_answer_when_the_helper_has() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let handled = h.state.ipc_clipboard_delete(ConnId(1), 2);
        let (req, body) = helper_request(&mut h, &mut peer);
        assert_eq!(body, Req::ClipboardDelete { entry: ClipId(2) });
        peer.send(&ToSkarn::Reply { req, result: Ok(Answer::Ok) }, Vec::new())
            .unwrap();
        assert_eq!(ipc_answer(&mut h, &mut peer, handled).unwrap(), json!({}));

        let handled = h.state.ipc_clipboard_clear(ConnId(1));
        let (req, body) = helper_request(&mut h, &mut peer);
        assert_eq!(body, Req::ClipboardWipe);
        let failed = ToSkarn::Reply {
            req,
            result: Err(Failure::Failed("disk".into())),
        };
        peer.send(&failed, Vec::new()).unwrap();
        let error = ipc_answer(&mut h, &mut peer, handled).unwrap_err();
        assert_eq!(error.code, ErrorCode::IoError);
    }

    #[test]
    fn a_request_to_a_helper_that_goes_away_fails() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let handled = h.state.ipc_clipboard_clear(ConnId(1));
        let _ = helper_request(&mut h, &mut peer);
        drop(peer);
        let job = match handled {
            Handled::Pending(job) => job,
            Handled::Done(result) => panic!("{result:?}"),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.state.ipc.jobs.get(&job).is_some_and(|entry| entry.early.is_none()) {
            assert!(Instant::now() < deadline, "never failed");
            turn(&mut h);
            std::thread::sleep(Duration::from_millis(1));
        }
        let reply = h.state.ipc.jobs[&job].early.clone().unwrap();
        let ReplyResult::Error(error) = reply.result else {
            panic!("an error");
        };
        assert_eq!(error.code, ErrorCode::Unsupported);
    }

    #[test]
    fn setting_text_makes_skarn_the_owner_and_the_history_records_it() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        let set = ClipboardSetParams {
            text: "from a script".into(),
        };
        h.state.ipc_clipboard_set(&set).unwrap();
        let owned = h.state.owned_selection(SelectionTarget::Clipboard).unwrap();
        assert_eq!(&owned.bytes(UTF8).unwrap()[..], b"from a script");
        let (_, mime_types, source) = offer(&mut h, &mut peer);
        assert_eq!(mime_types, TEXT_MIME_TYPES);
        assert_eq!(source, ClipSource::default());
        let error = h
            .state
            .ipc_clipboard_set(&ClipboardSetParams {
                text: "x".repeat(ClipboardSetParams::MAX_BYTES + 1),
            })
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::TooLarge);
    }

    #[test]
    fn the_topic_carries_metadata_never_contents() {
        let Some((mut h, mut peer)) = setup() else {
            return;
        };
        publish(&mut h, &mut peer, 1, history());
        let entries = h.state.ipc_clipboard_entries();
        assert_eq!(entries.iter().map(|entry| entry.id).collect::<Vec<_>>(), [5, 4, 3, 2, 1]);
        for entry in &entries {
            assert_eq!(entry.preview, None, "no preview in events");
            assert!(entry.files.is_empty(), "no paths in events");
        }
        let files = entries.iter().find(|entry| entry.kind == ClipboardKind::Files).unwrap();
        assert_eq!(files.count, Some(5));
        assert_eq!(files.app_id.as_deref(), Some("org.kde.dolphin"));
        let text = serde_json::to_string(&entries).unwrap();
        assert!(!text.contains("hello world") && !text.contains("a.txt") && !text.contains("example.org"));
        // The generation moves with the domain, so the topic is built again.
        let before = h.state.panel.core.clipboard_gen;
        publish(&mut h, &mut peer, 2, Vec::new());
        assert!(h.state.panel.core.clipboard_gen > before);
        assert!(h.state.ipc_clipboard_entries().is_empty());
    }
}
