//! The portal's end of `skarn_portal_v1`: `skarn_portal_manager_v1`, the global Skarn shows only
//! to the portal it spawned.
//!
//! Right after the bind Skarn sends what it can do (`capabilities`, once), the identity of every
//! output (`output_identity`, paired with the outputs by name in the model) and a first batch of
//! variables to export (`export_environment` … `export_environment_done`). The startup
//! roundtrips wait for all three, so the D-Bus side knows the capabilities before it serves and
//! finds the first batch among its events before it claims its name. Later, Skarn sends the
//! identity of each new output and a new batch whenever an exported variable changes; every
//! batch goes to the D-Bus side as it is complete.
//!
//! `ready` tells Skarn that the portal serves, which releases its startup commands. The D-Bus
//! side asks for it once it has applied the first batch and owns its name; Skarn raises a
//! protocol error on a second one, so it goes out once at most, and never before a batch
//! arrived.
//!
//! Pickers, dialogs, shortcut grabs, dialog clients and workspace sources, the rest of the
//! manager, come with the features that need them.

use std::collections::VecDeque;

use skarn_protocols::portal::v1::client::skarn_portal_manager_v1::{self, Capability, SkarnPortalManagerV1};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

use super::MediaState;
use super::api::{Capabilities, MediaEvent};
use super::model::OutputIdentity;

/// The manager's version: every interface of the protocol is version 1 and stays so.
const VERSION: u32 = 1;

/// The longest string Skarn accepts in a request (`invalid_string` beyond it, which ends the
/// connection).
pub const MAX_STRING: usize = 4096;

/// What answers a [`query_toplevel`](MediaState::query_toplevel): the window's logical size, or
/// `None` when Skarn knows no window of that identifier or cannot be asked.
pub type ToplevelSizeReply = Box<dyn FnOnce(&mut MediaState, Option<(i32, i32)>)>;

/// Where `ready` stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Ready {
    /// The D-Bus side has not asked for it.
    #[default]
    NotAsked,
    /// Asked before Skarn sent a batch: it goes out after the first one.
    AfterBatch,
    Sent,
}

/// The manager and what came through it.
#[derive(Default)]
pub struct SkarnPortal {
    manager: Option<SkarnPortalManagerV1>,
    /// `None` until the `capabilities` event.
    capabilities: Option<Capability>,
    /// The batch Skarn is sending.
    batch: Vec<(String, String)>,
    /// How many batches were complete.
    batches: u64,
    ready: Ready,
    /// The `query_toplevel` requests Skarn has not answered, in order: it answers each with one
    /// `toplevel_info`, in the order asked.
    queries: VecDeque<(String, ToplevelSizeReply)>,
}

impl std::fmt::Debug for SkarnPortal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkarnPortal")
            .field("manager", &self.manager)
            .field("capabilities", &self.capabilities)
            .field("batch", &self.batch)
            .field("batches", &self.batches)
            .field("ready", &self.ready)
            .field("queries", &self.queries.len())
            .finish()
    }
}

impl SkarnPortal {
    /// Binds the manager global `global`. Returns whether it did: there is only ever one.
    pub(super) fn bind(
        &mut self,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) -> bool {
        if self.manager.is_some() {
            tracing::warn!("ignoring a second skarn_portal_manager_v1 global ({global})");
            return false;
        }
        self.manager =
            Some(registry.bind::<SkarnPortalManagerV1, (), MediaState>(global, version.min(VERSION), qh, ()));
        true
    }

    /// Whether Skarn shows the portal its manager: only to the portal it spawned, and to
    /// ordinary clients with `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`.
    pub fn is_bound(&self) -> bool {
        self.manager.is_some()
    }

    /// What Skarn said it implements; all off without the manager.
    pub fn capability(&self) -> Capability {
        self.capabilities.unwrap_or(Capability::empty())
    }

    /// Whether Skarn has sent the `capabilities` event yet.
    pub fn has_capabilities(&self) -> bool {
        self.capabilities.is_some()
    }

    /// How many export batches Skarn completed so far.
    pub fn batches(&self) -> u64 {
        self.batches
    }

    /// Sets the flags the manager's capabilities decide.
    pub fn apply_capabilities(&self, capabilities: &mut Capabilities) {
        let flags = self.capability();
        capabilities.picker = flags.contains(Capability::Picker);
        capabilities.workspace_source = flags.contains(Capability::WorkspaceSource);
        capabilities.shortcuts = flags.contains(Capability::Shortcuts);
        capabilities.dialog_clients = flags.contains(Capability::DialogClients);
        capabilities.cursor_sessions = flags.contains(Capability::CursorSessions);
    }

    /// Tells Skarn that the portal serves (`ready`), once: at once when Skarn has sent its first
    /// export batch, else after it. Without the manager there is nobody to tell.
    pub fn ready(&mut self) {
        let Some(manager) = &self.manager else {
            tracing::debug!("no skarn_portal_manager_v1: nobody to tell that the portal is ready");
            return;
        };
        match self.ready {
            Ready::Sent => tracing::debug!("Skarn knows already that the portal is ready"),
            Ready::NotAsked | Ready::AfterBatch if self.batches == 0 => {
                tracing::warn!("ready before Skarn sent the environment: telling Skarn once it has");
                self.ready = Ready::AfterBatch;
            }
            Ready::NotAsked | Ready::AfterBatch => {
                manager.ready();
                self.ready = Ready::Sent;
                tracing::info!("told Skarn that the portal is ready");
            }
        }
    }

    /// Asks Skarn for the size of the window `identifier`, or hands `reply` back when it cannot
    /// be asked.
    fn query_toplevel(&mut self, identifier: &str, reply: ToplevelSizeReply) -> Result<(), ToplevelSizeReply> {
        let Some(manager) = &self.manager else {
            return Err(reply);
        };
        if identifier.len() > MAX_STRING {
            return Err(reply);
        }
        manager.query_toplevel(identifier.to_owned());
        self.queries.push_back((identifier.to_owned(), reply));
        Ok(())
    }
}

impl MediaState {
    /// Asks Skarn for the current logical size of the window `identifier` (`query_toplevel`),
    /// which the size property of a window stream restored without the picker needs. `reply`
    /// runs when Skarn answers, or at once with `None` without the manager or for an identifier
    /// Skarn would refuse.
    pub fn query_toplevel(&mut self, identifier: &str, reply: ToplevelSizeReply) {
        if let Err(reply) = self.portal.query_toplevel(identifier, reply) {
            reply(self, None);
        }
    }
}

impl Dispatch<SkarnPortalManagerV1, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        use skarn_portal_manager_v1::Event;
        let portal = &mut state.portal;
        match event {
            Event::Capabilities { flags } => {
                // Bits this portal does not know are features it does not use.
                let flags = match flags {
                    WEnum::Value(flags) => flags,
                    WEnum::Unknown(raw) => Capability::from_bits_truncate(raw),
                };
                if portal.capabilities.replace(flags).is_some() {
                    tracing::warn!("Skarn sent its capabilities twice; using the latest");
                }
                tracing::info!("Skarn's portal capabilities: {flags:?}");
            }
            Event::OutputIdentity {
                name,
                make,
                model,
                serial,
            } => {
                tracing::debug!(output = name, make, model, serial, "output identity");
                state.model.set_identity(name, OutputIdentity { make, model, serial });
            }
            Event::ExportEnvironment { name, value } => portal.batch.push((name, value)),
            Event::ExportEnvironmentDone => {
                let batch = std::mem::take(&mut portal.batch);
                portal.batches += 1;
                let names: Vec<&str> = batch.iter().map(|(name, _)| name.as_str()).collect();
                tracing::debug!("environment batch {}: {}", portal.batches, names.join(" "));
                // The D-Bus side may have ended first.
                let _ = state.events.send(MediaEvent::Environment(batch));
                if portal.ready == Ready::AfterBatch {
                    portal.ready();
                }
            }
            Event::ToplevelInfo {
                identifier,
                width,
                height,
            } => {
                let Some((asked, reply)) = portal.queries.pop_front() else {
                    tracing::warn!("Skarn answered a window query nobody asked ({identifier:?})");
                    return;
                };
                if asked != identifier {
                    tracing::warn!("Skarn answered the query for {asked:?} with {identifier:?}");
                }
                let size = (width > 0 && height > 0).then_some((width, height));
                reply(state, size);
            }
            _ => {}
        }
    }
}
