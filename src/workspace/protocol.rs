//! ext-workspace-v1: the workspaces as a bar sees them (01 §5).
//!
//! Every connected output is a *group*, in layout order, with no capabilities (workspaces are
//! created by Skarn, never by clients). Every workspace is a workspace object in creation order:
//! a regular one with its number as `id`, its name (or its number) as `name` and `[number]` as
//! its coordinates; a special one as `"special:NAME"`, named NAME, without coordinates and always
//! `hidden`, as Hyprland does, so that bars filtering on that bit never show scratchpads. A
//! workspace is in the group of the output it is on, and in none while no output is connected.
//!
//! # How the state reaches the clients
//!
//! Skarn describes the model as a [`Snapshot`] once per main-loop turn in which something changed
//! ([`snapshot_of`]), and [`ExtWorkspaceState::update`] compares it with what each manager was
//! told and sends only the difference, followed by one `done`. A manager that binds is told the
//! last snapshot, followed by `done`, so it never waits for a change to learn the state. The
//! order of the events of one update is fixed: new groups (with their outputs), new workspaces
//! (with every property), changed properties, workspaces leaving groups, workspaces entering
//! groups, removed workspaces, removed groups. So a workspace whose output goes is moved to its
//! new group before the old group is removed, and a removed workspace has left its group before
//! `removed`, as the protocol requires.
//!
//! # Requests
//!
//! The requests a manager's objects send are collected until the manager's `commit` and handed
//! to [`ExtWorkspaceHandler::ext_workspace_commit`] in order, which applies them to the model; the
//! events that follow go out in the same loop turn. A request on an object that was removed
//! (`removed` was sent) is dropped, as is everything a manager collected when it stops. The
//! protocol has no error reply: requests the compositor cannot honour are ignored.
//!
//! Dispatch is generic over [`ExtWorkspaceHandler`], so the harness (`tests.rs`) drives it without
//! the compositor.

use std::sync::atomic::{AtomicBool, Ordering};

use smithay::reexports::{
    wayland_protocols::ext::workspace::v1::server::{
        ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1, GroupCapabilities},
        ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1, WorkspaceCapabilities},
        ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
    },
    wayland_server::{
        backend::{ClientId, ObjectId},
        protocol::wl_output::WlOutput,
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    },
};
use tracing::debug;

use super::model::{WorkspaceId, WorkspaceSet};

/// The version of `ext_workspace_manager_v1` Skarn implements.
const VERSION: u32 = 1;

/// `state`: shown (a regular workspace active on its output, a special one shown over it).
pub const STATE_ACTIVE: u32 = 1;
/// `state`: a member asks for attention.
pub const STATE_URGENT: u32 = 2;
/// `state`: not for an ordinary workspace list (special workspaces, always).
pub const STATE_HIDDEN: u32 = 4;
/// `capabilities`: `activate` is honoured.
pub const CAP_ACTIVATE: u32 = 1;
/// `capabilities`: `deactivate` is honoured (special workspaces).
pub const CAP_DEACTIVATE: u32 = 2;
/// `capabilities`: `assign` is honoured.
pub const CAP_ASSIGN: u32 = 8;

/// What the compositor state provides to ext-workspace.
pub trait ExtWorkspaceHandler:
    GlobalDispatch<ExtWorkspaceManagerV1, ManagerGlobalData>
    + Dispatch<ExtWorkspaceManagerV1, ()>
    + Dispatch<ExtWorkspaceGroupHandleV1, GroupData>
    + Dispatch<ExtWorkspaceHandleV1, WorkspaceData>
    + 'static
{
    fn ext_workspace_state(&mut self) -> &mut ExtWorkspaceState;
    /// The requests one manager sent before `commit`, in order (never empty).
    fn ext_workspace_commit(&mut self, requests: Vec<WorkspaceRequest>);
    /// The `wl_output`s `client` has bound for the output called `output`.
    fn ext_workspace_outputs(&self, output: &str, client: &Client) -> Vec<WlOutput>;
}

/// A request of a client, as the model understands it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceRequest {
    Activate(WorkspaceId),
    Deactivate(WorkspaceId),
    /// The workspace, and the output of the group it is assigned to.
    Assign(WorkspaceId, String),
    Remove(WorkspaceId),
}

/// What clients are told; built from the model by [`snapshot_of`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// The connected outputs' names, in layout order.
    pub groups: Vec<String>,
    /// In creation order.
    pub workspaces: Vec<WorkspaceView>,
}

/// One workspace as clients see it.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceView {
    pub id: WorkspaceId,
    /// `"3"`, `"special:magic"`: the IPC's id as well (contract A4).
    pub ext_id: String,
    /// Its name, else its number; a special workspace's name.
    pub name: String,
    /// `Some([number])` for a regular workspace; `None` (never sent) for a special one.
    pub coordinates: Option<Vec<u32>>,
    /// [`STATE_ACTIVE`] | [`STATE_URGENT`] | [`STATE_HIDDEN`].
    pub state: u32,
    /// [`CAP_ACTIVATE`] | [`CAP_DEACTIVATE`] | [`CAP_ASSIGN`].
    pub capabilities: u32,
    /// The output it is on; `None` while it is on no connected output.
    pub group: Option<String>,
}

/// The snapshot of `set`; `urgent` says which windows ask for attention.
pub fn snapshot_of<W: Clone + PartialEq>(set: &WorkspaceSet<W>, urgent: impl Fn(&W) -> bool) -> Snapshot {
    let groups: Vec<String> = set.outputs().iter().map(|slot| slot.name.clone()).collect();
    let workspaces = set
        .iter()
        .map(|ws| {
            let mut state = 0;
            if set.is_visible(ws.id) {
                state |= STATE_ACTIVE;
            }
            if ws.members.iter().any(|member| urgent(&member.window)) {
                state |= STATE_URGENT;
            }
            let (name, coordinates, capabilities) = match (&ws.kind, ws.number()) {
                (super::model::WorkspaceKind::Special { name }, _) => {
                    state |= STATE_HIDDEN;
                    (name.clone(), None, CAP_ACTIVATE | CAP_DEACTIVATE | CAP_ASSIGN)
                }
                (_, number) => {
                    let number = number.unwrap_or_default();
                    let name = ws.name.clone().unwrap_or_else(|| number.to_string());
                    (name, Some(vec![number]), CAP_ACTIVATE | CAP_ASSIGN)
                }
            };
            // A workspace whose output is not connected (any more) is in no group.
            let group = ws.output.clone().filter(|output| groups.contains(output));
            WorkspaceView {
                id: ws.id,
                ext_id: ws.reference().to_string(),
                name,
                coordinates,
                state,
                capabilities,
                group,
            }
        })
        .collect();
    Snapshot { groups, workspaces }
}

/// The global's data: who may see it.
pub struct ManagerGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

/// A group object's data.
#[derive(Debug)]
pub struct GroupData {
    /// The output the group stands for.
    output: String,
    /// `removed` was sent: requests naming it are dropped.
    inert: AtomicBool,
}

/// A workspace object's data.
#[derive(Debug)]
pub struct WorkspaceData {
    id: WorkspaceId,
    /// The manager that announced it, which collects its requests.
    manager: ObjectId,
    /// `removed` was sent: its requests are dropped.
    inert: AtomicBool,
}

/// A group as one manager was told of it.
#[derive(Debug)]
struct GroupRecord {
    output: String,
    handle: ExtWorkspaceGroupHandleV1,
    /// The `wl_output`s `output_enter` was sent for, for `output_leave` once the output is gone.
    outputs: Vec<WlOutput>,
}

/// A workspace as one manager was told of it.
#[derive(Debug)]
struct WorkspaceRecord {
    view: WorkspaceView,
    handle: ExtWorkspaceHandleV1,
}

/// One bound manager: what it was told, and the requests it collected since its last `commit`.
#[derive(Debug)]
struct Manager {
    manager: ExtWorkspaceManagerV1,
    groups: Vec<GroupRecord>,
    workspaces: Vec<WorkspaceRecord>,
    pending: Vec<WorkspaceRequest>,
}

/// The ext-workspace global and every manager bound to it.
#[derive(Debug)]
pub struct ExtWorkspaceState {
    dh: DisplayHandle,
    managers: Vec<Manager>,
    /// What every manager was told last; a manager that binds is told this.
    current: Snapshot,
}

impl ExtWorkspaceState {
    /// The global, shown to the clients `filter` accepts.
    pub fn new<D: ExtWorkspaceHandler>(
        dh: &DisplayHandle,
        filter: impl Fn(&Client) -> bool + Send + Sync + 'static,
    ) -> Self {
        dh.create_global::<D, ExtWorkspaceManagerV1, _>(
            VERSION,
            ManagerGlobalData {
                filter: Box::new(filter),
            },
        );
        ExtWorkspaceState {
            dh: dh.clone(),
            managers: Vec::new(),
            current: Snapshot::default(),
        }
    }

    /// Sends every manager the difference between what it was told and `snapshot`, then `done`
    /// to every manager that got anything. An associated function rather than a method because
    /// the clients' `wl_output`s come from the handler that owns this state.
    pub fn update<D: ExtWorkspaceHandler>(state: &mut D, snapshot: Snapshot) {
        if state.ext_workspace_state().current == snapshot {
            return;
        }
        let clients: Vec<Option<Client>> = state
            .ext_workspace_state()
            .managers
            .iter()
            .map(|manager| manager.manager.client())
            .collect();
        let outputs: Vec<Vec<(String, Vec<WlOutput>)>> = clients
            .iter()
            .map(|client| match client {
                Some(client) => group_outputs(state, &snapshot, client),
                None => Vec::new(),
            })
            .collect();
        let this = state.ext_workspace_state();
        for (manager, outputs) in this.managers.iter_mut().zip(&outputs) {
            manager.sync::<D>(&this.dh, &snapshot, outputs, false);
        }
        this.current = snapshot;
    }

    /// `wl_output` of the output called `output` was bound: `output_enter` on its group for the
    /// managers of the same client, then `done`.
    pub fn output_bound(&mut self, output: &str, wl_output: &WlOutput) {
        let Some(client) = wl_output.client() else {
            return;
        };
        for manager in &mut self.managers {
            if manager.manager.client().map(|other| other.id()) != Some(client.id()) {
                continue;
            }
            let Some(group) = manager.groups.iter_mut().find(|group| group.output == output) else {
                continue;
            };
            if group.outputs.contains(wl_output) {
                continue;
            }
            group.handle.output_enter(wl_output);
            group.outputs.push(wl_output.clone());
            manager.manager.done();
        }
    }

    /// The number of managers bound (for the tests).
    #[cfg(test)]
    pub(crate) fn managers(&self) -> usize {
        self.managers.len()
    }

    fn manager_mut(&mut self, id: &ObjectId) -> Option<&mut Manager> {
        self.managers
            .iter_mut()
            .find(|manager| Resource::id(&manager.manager) == *id)
    }
}

/// The `wl_output`s `client` bound for each group of `snapshot`.
fn group_outputs<D: ExtWorkspaceHandler>(
    state: &D,
    snapshot: &Snapshot,
    client: &Client,
) -> Vec<(String, Vec<WlOutput>)> {
    snapshot
        .groups
        .iter()
        .map(|output| (output.clone(), state.ext_workspace_outputs(output, client)))
        .collect()
}

impl Manager {
    fn new(manager: ExtWorkspaceManagerV1) -> Self {
        Manager {
            manager,
            groups: Vec::new(),
            workspaces: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Sends what this manager does not know of `snapshot` (see the [module docs](self) for the
    /// order), then `done` if anything was sent or `always_done` (a bind) says so.
    fn sync<D: ExtWorkspaceHandler>(
        &mut self,
        dh: &DisplayHandle,
        snapshot: &Snapshot,
        outputs: &[(String, Vec<WlOutput>)],
        always_done: bool,
    ) {
        let Some(client) = self.manager.client() else {
            return;
        };
        let version = self.manager.version();
        let mut sent = false;

        // New groups, with the client's outputs.
        for output in &snapshot.groups {
            if self.groups.iter().any(|group| group.output == *output) {
                continue;
            }
            let data = GroupData {
                output: output.clone(),
                inert: AtomicBool::new(false),
            };
            let Ok(handle) = client.create_resource::<ExtWorkspaceGroupHandleV1, _, D>(dh, version, data) else {
                continue;
            };
            self.manager.workspace_group(&handle);
            handle.capabilities(GroupCapabilities::empty());
            let wl_outputs: Vec<WlOutput> = outputs
                .iter()
                .find(|(name, _)| name == output)
                .map(|(_, wl_outputs)| wl_outputs.clone())
                .unwrap_or_default();
            for wl_output in &wl_outputs {
                handle.output_enter(wl_output);
            }
            self.groups.push(GroupRecord {
                output: output.clone(),
                handle,
                outputs: wl_outputs,
            });
            sent = true;
        }

        // New workspaces, with every property; they enter their group below.
        for view in &snapshot.workspaces {
            if self.workspaces.iter().any(|record| record.view.id == view.id) {
                continue;
            }
            let data = WorkspaceData {
                id: view.id,
                manager: Resource::id(&self.manager),
                inert: AtomicBool::new(false),
            };
            let Ok(handle) = client.create_resource::<ExtWorkspaceHandleV1, _, D>(dh, version, data) else {
                continue;
            };
            self.manager.workspace(&handle);
            handle.id(view.ext_id.clone());
            handle.name(view.name.clone());
            if let Some(coordinates) = &view.coordinates {
                handle.coordinates(encode_coordinates(coordinates));
            }
            handle.state(ext_workspace_handle_v1::State::from_bits_retain(view.state));
            handle.capabilities(WorkspaceCapabilities::from_bits_retain(view.capabilities));
            self.workspaces.push(WorkspaceRecord {
                view: WorkspaceView {
                    group: None,
                    ..view.clone()
                },
                handle,
            });
            sent = true;
        }

        // Changed properties (`id` never changes).
        for view in &snapshot.workspaces {
            let Some(record) = self.workspaces.iter_mut().find(|record| record.view.id == view.id) else {
                continue;
            };
            let handle = &record.handle;
            if record.view.name != view.name {
                handle.name(view.name.clone());
                sent = true;
            }
            if record.view.coordinates != view.coordinates {
                if let Some(coordinates) = &view.coordinates {
                    handle.coordinates(encode_coordinates(coordinates));
                    sent = true;
                }
            }
            if record.view.state != view.state {
                handle.state(ext_workspace_handle_v1::State::from_bits_retain(view.state));
                sent = true;
            }
            if record.view.capabilities != view.capabilities {
                handle.capabilities(WorkspaceCapabilities::from_bits_retain(view.capabilities));
                sent = true;
            }
            record.view = WorkspaceView {
                group: record.view.group.clone(),
                ..view.clone()
            };
        }

        // Workspaces leaving their group: moved, dangling or removed.
        let new_group = |id: WorkspaceId| -> Option<&String> {
            snapshot
                .workspaces
                .iter()
                .find(|view| view.id == id)
                .and_then(|view| view.group.as_ref())
        };
        for record in &mut self.workspaces {
            let Some(old) = &record.view.group else {
                continue;
            };
            if new_group(record.view.id) == Some(old) {
                continue;
            }
            if let Some(group) = self.groups.iter().find(|group| group.output == *old) {
                if group.handle.is_alive() && record.handle.is_alive() {
                    group.handle.workspace_leave(&record.handle);
                }
            }
            record.view.group = None;
            sent = true;
        }

        // Workspaces entering their (new) group.
        for record in &mut self.workspaces {
            let Some(new) = new_group(record.view.id) else {
                continue;
            };
            if record.view.group.as_ref() == Some(new) {
                continue;
            }
            let Some(group) = self.groups.iter().find(|group| group.output == *new) else {
                continue;
            };
            if group.handle.is_alive() && record.handle.is_alive() {
                group.handle.workspace_enter(&record.handle);
            }
            record.view.group = Some(new.clone());
            sent = true;
        }

        // Removed workspaces (they left their group above).
        self.workspaces.retain(|record| {
            if snapshot.workspaces.iter().any(|view| view.id == record.view.id) {
                return true;
            }
            if let Some(data) = record.handle.data::<WorkspaceData>() {
                data.inert.store(true, Ordering::Relaxed);
            }
            record.handle.removed();
            sent = true;
            false
        });

        // Removed groups: their workspaces have moved or dangle by now.
        self.groups.retain(|group| {
            if snapshot.groups.contains(&group.output) {
                return true;
            }
            if let Some(data) = group.handle.data::<GroupData>() {
                data.inert.store(true, Ordering::Relaxed);
            }
            for wl_output in &group.outputs {
                if wl_output.is_alive() {
                    group.handle.output_leave(wl_output);
                }
            }
            group.handle.removed();
            sent = true;
            false
        });

        if sent || always_done {
            self.manager.done();
        }
    }
}

/// `coordinates`: an array of `u32` in the host's byte order.
fn encode_coordinates(coordinates: &[u32]) -> Vec<u8> {
    coordinates.iter().flat_map(|value| value.to_ne_bytes()).collect()
}

/*
 * Dispatch
 */

impl<D: ExtWorkspaceHandler> GlobalDispatch<ExtWorkspaceManagerV1, ManagerGlobalData, D> for ExtWorkspaceState {
    fn bind(
        state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        _global_data: &ManagerGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        let snapshot = state.ext_workspace_state().current.clone();
        let outputs = group_outputs(state, &snapshot, client);
        let this = state.ext_workspace_state();
        let mut record = Manager::new(manager);
        record.sync::<D>(&this.dh, &snapshot, &outputs, true);
        this.managers.push(record);
    }

    fn can_view(client: Client, global_data: &ManagerGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D: ExtWorkspaceHandler> Dispatch<ExtWorkspaceManagerV1, (), D> for ExtWorkspaceState {
    fn request(
        state: &mut D,
        _client: &Client,
        manager: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        let id = Resource::id(manager);
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                let Some(record) = state.ext_workspace_state().manager_mut(&id) else {
                    return;
                };
                let requests = std::mem::take(&mut record.pending);
                if !requests.is_empty() {
                    state.ext_workspace_commit(requests);
                }
            }
            ext_workspace_manager_v1::Request::Stop => {
                // What it collected goes with it; `finished` destroys the object, so a later
                // request on it is `invalid_object`, as the protocol says.
                state
                    .ext_workspace_state()
                    .managers
                    .retain(|record| Resource::id(&record.manager) != id);
                manager.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, manager: &ExtWorkspaceManagerV1, _data: &()) {
        let id = Resource::id(manager);
        state
            .ext_workspace_state()
            .managers
            .retain(|record| Resource::id(&record.manager) != id);
    }
}

impl<D: ExtWorkspaceHandler> Dispatch<ExtWorkspaceGroupHandleV1, GroupData, D> for ExtWorkspaceState {
    fn request(
        _state: &mut D,
        _client: &Client,
        _group: &ExtWorkspaceGroupHandleV1,
        request: ext_workspace_group_handle_v1::Request,
        data: &GroupData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        if let ext_workspace_group_handle_v1::Request::CreateWorkspace { workspace } = request {
            // The capability is not advertised: workspaces are Skarn's to create.
            debug!(
                output = data.output,
                workspace, "ext-workspace: create_workspace ignored"
            );
        }
    }
}

impl<D: ExtWorkspaceHandler> Dispatch<ExtWorkspaceHandleV1, WorkspaceData, D> for ExtWorkspaceState {
    fn request(
        state: &mut D,
        _client: &Client,
        _workspace: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        data: &WorkspaceData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use ext_workspace_handle_v1::Request;
        if data.inert.load(Ordering::Relaxed) {
            return;
        }
        let request = match request {
            Request::Activate => WorkspaceRequest::Activate(data.id),
            Request::Deactivate => WorkspaceRequest::Deactivate(data.id),
            Request::Remove => WorkspaceRequest::Remove(data.id),
            Request::Assign { workspace_group } => {
                let Some(group) = workspace_group.data::<GroupData>() else {
                    return;
                };
                if group.inert.load(Ordering::Relaxed) {
                    return;
                }
                WorkspaceRequest::Assign(data.id, group.output.clone())
            }
            _ => return,
        };
        // A manager that stopped collects nothing more.
        if let Some(manager) = state.ext_workspace_state().manager_mut(&data.manager) {
            manager.pending.push(request);
        }
    }
}

/// Implements the dispatch of ext-workspace's objects for `$ty` (an [`ExtWorkspaceHandler`]).
#[macro_export]
macro_rules! delegate_ext_workspace {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_manager_v1::ExtWorkspaceManagerV1: $crate::workspace::protocol::ManagerGlobalData
        ] => $crate::workspace::protocol::ExtWorkspaceState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_manager_v1::ExtWorkspaceManagerV1: ()
        ] => $crate::workspace::protocol::ExtWorkspaceState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_group_handle_v1::ExtWorkspaceGroupHandleV1: $crate::workspace::protocol::GroupData
        ] => $crate::workspace::protocol::ExtWorkspaceState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_handle_v1::ExtWorkspaceHandleV1: $crate::workspace::protocol::WorkspaceData
        ] => $crate::workspace::protocol::ExtWorkspaceState);
    };
}
