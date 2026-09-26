//! Dialog clients: the portal's dialogs over the window of the application that asked for them.
//!
//! The portal runs its file dialog (`skarn-file-chooser`) as a process of its own, and the
//! application that asked for it names the window it asked from (`parent_window`). So that the
//! dialog comes up over that window and stays above it, the portal connects the dialog process
//! through Skarn: it hands Skarn one end of a socket pair (`create_dialog_client`) and the process
//! the other as `WAYLAND_SOCKET`. Skarn adds the socket as a client of its own with the role
//! [`ClientRole::PortalDialog`]: unprivileged, it may list windows but never capture
//! ([`crate::capture::policy`]) or see the portal protocol. It resolves `parent_window`
//! ([`crate::portal::parent`]) and answers `parent` at once, with the parent's application id,
//! which the dialog keeps its per-application state under.
//!
//! # The link
//!
//! The [`DialogLink`] ties the client to the parent for as long as the portal keeps its
//! `skarn_portal_dialog_v1`. Every toplevel the client creates meanwhile is a transient child of
//! the parent ([`TransientKind::PortalDialog`], see [`crate::window`]): centred over it when it
//! maps, kept above it (also above it when it is fullscreen) and, when the link is modal (the
//! portal's default), taking the keyboard focus whenever the parent would get it. Clicks on the
//! parent still reach the parent. A dialog whose `parent_window` named no live window is an
//! ordinary window, placed like any other.
//!
//! # Endings
//!
//! * The parent closes for good (its toplevel is destroyed, the X11 window is unmapped or
//!   destroyed, XWayland exits): the link sends `parent_closed`, once, and the dialog's windows
//!   become ordinary windows. The portal answers the application's request and terminates the
//!   dialog process.
//! * The portal destroys `skarn_portal_dialog_v1` (once the dialog process exited, or because the
//!   portal itself went away): the link is forgotten and the dialog's windows, if any are left,
//!   become ordinary windows. The client stays until its process exits.
//! * The dialog client disconnects: its windows go; the link stays, harmlessly, until the portal
//!   destroys it.

use std::{os::unix::net::UnixStream, sync::Arc};

use skarn_protocols::portal::v1::server::skarn_portal_dialog_v1::SkarnPortalDialogV1;
use smithay::{
    desktop::Window,
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Client, DisplayHandle, Resource},
    utils::IsAlive,
};
use tracing::{debug, info, warn};

use super::{protocol::PortalHandler, PortalState};
use crate::{
    capture::toplevels::clip,
    client::{client_role, ClientRole, ClientState, DialogId},
    state::Skarn,
    window::{self, Transient, TransientKind},
};

/// What Skarn keeps of a dialog client the portal connected (see the [module docs](self)).
#[derive(Debug)]
pub struct DialogLink {
    /// The object, which `parent_closed` goes to.
    resource: SkarnPortalDialogV1,
    /// The window the client's toplevels are transient children of: none when `parent_window`
    /// named none, and none any more once that window closed.
    parent: Option<Window>,
    /// The keyboard focus goes to the client's toplevels whenever it would go to the parent.
    modal: bool,
}

impl PortalState {
    /// The window the toplevels of dialog client `dialog` belong to, while it lives, and whether
    /// they are modal. `None` without a link or without a parent.
    pub fn dialog_parent(&self, dialog: DialogId) -> Option<(Window, bool)> {
        let link = self.dialogs.get(&dialog)?;
        let parent = link.parent.as_ref().filter(|parent| parent.alive())?;
        Some((parent.clone(), link.modal))
    }

    /// `window` closed for good: every link whose parent it was sends `parent_closed`, once, and
    /// has no parent from now on. Returns those links' dialog clients, oldest first, the order
    /// they were told in.
    pub fn dialog_parent_closed(&mut self, window: &Window) -> Vec<DialogId> {
        let mut closed: Vec<DialogId> = self
            .dialogs
            .iter()
            .filter(|(_, link)| link.parent.as_ref() == Some(window))
            .map(|(dialog, _)| *dialog)
            .collect();
        closed.sort_unstable();
        for dialog in &closed {
            if let Some(link) = self.dialogs.get_mut(dialog) {
                link.parent = None;
                link.resource.parent_closed();
            }
        }
        closed
    }

    /// Forgets the link of dialog client `dialog`, whose object was destroyed. Whether there was
    /// one.
    pub(super) fn dialog_ended(&mut self, dialog: DialogId) -> bool {
        self.dialogs.remove(&dialog).is_some()
    }
}

/// Answers `create_dialog_client` (see the [module docs](self)): adds `socket`, handed in by the
/// `portal` client, as dialog client `dialog`, answers `parent` on `resource` with the window
/// `parent_window` names and keeps the link.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_dialog_client<D: PortalHandler>(
    state: &mut D,
    dh: &DisplayHandle,
    portal: &Client,
    resource: SkarnPortalDialogV1,
    dialog: DialogId,
    socket: UnixStream,
    parent_window: &str,
    modal: bool,
) {
    let added = insert_dialog_client(dh, portal, socket, dialog, parent_window, modal);
    // A client that could not be added never maps anything to put over a parent.
    let parent = if added {
        state.portal_parent_window(parent_window)
    } else {
        None
    };
    let app_id = parent
        .as_ref()
        .map(|parent| clip(window::app_id(parent)))
        .unwrap_or_default();
    resource.parent(parent.is_some().into(), app_id.clone());
    debug!(
        dialog,
        parent_window,
        found = parent.is_some(),
        app_id,
        modal,
        "dialog client parented"
    );
    let link = DialogLink {
        resource,
        parent,
        modal,
    };
    state.portal_state().dialogs.insert(dialog, link);
}

/// Inserts `socket`, handed in by `portal` through `create_dialog_client`, as the dialog client
/// `dialog`: an unprivileged client like one of the display socket. Its program is unknown (the
/// socket's peer credentials name the portal, which created it). A failure is logged and
/// returned; the portal still gets its `parent` answer and sees its dialog process fail to
/// connect.
fn insert_dialog_client(
    dh: &DisplayHandle,
    portal: &Client,
    socket: UnixStream,
    dialog: DialogId,
    parent_window: &str,
    modal: bool,
) -> bool {
    let data = Arc::new(ClientState::with_role(ClientRole::PortalDialog { dialog }));
    match dh.clone().insert_client(socket, data.clone()) {
        Ok(client) => {
            info!(
                client = ?client.id(),
                portal = ?portal.id(),
                dialog,
                parent_window,
                modal,
                role = %data.role,
                "wayland client connected"
            );
            true
        }
        Err(err) => {
            warn!(dialog, "cannot add the portal's dialog client: {err}");
            false
        }
    }
}

impl Skarn {
    /// The transient marker of the new toplevel `surface`: a child of its link's parent when its
    /// client is a dialog client whose link has one (see the [module docs](self)). `None` for
    /// every other toplevel.
    pub(crate) fn dialog_transient(&self, surface: &WlSurface) -> Option<Transient> {
        let client = surface.client()?;
        let Some(&ClientRole::PortalDialog { dialog }) = client_role(&client) else {
            return None;
        };
        let (parent, modal) = self.portal.dialog_parent(dialog)?;
        Some(Transient {
            parent,
            modal,
            kind: TransientKind::PortalDialog(dialog),
        })
    }

    /// `window` closed for good ([`Skarn::on_window_closed`]): the dialog links whose parent it
    /// was send `parent_closed`, and its transient children, portal dialogs or not, become
    /// ordinary windows.
    pub(crate) fn portal_window_closed(&mut self, window: &Window) {
        let dialogs = self.portal.dialog_parent_closed(window);
        if !dialogs.is_empty() {
            debug!(?dialogs, "the parent window of dialog clients closed");
        }
        self.clear_transients(|transient| transient.parent == *window);
    }

    /// The link of dialog client `dialog` ended: its toplevels become ordinary windows.
    pub(crate) fn dialog_link_ended(&mut self, dialog: DialogId) {
        self.clear_transients(|transient| transient.kind == TransientKind::PortalDialog(dialog));
    }

    /// Makes every window whose transient marker `matches` an ordinary window, mapped or
    /// minimized, and reports each (`PARENT`).
    fn clear_transients(&mut self, matches: impl Fn(&Transient) -> bool) {
        let children: Vec<Window> = self
            .space
            .elements()
            .chain(self.minimized.iter().map(|minimized| &minimized.window))
            .filter(|child| window::transient(child).is_some_and(|transient| matches(&transient)))
            .cloned()
            .collect();
        for child in &children {
            window::set_transient(child, None);
            self.on_window_changed(child, crate::hooks::WindowChange::PARENT);
        }
    }
}
