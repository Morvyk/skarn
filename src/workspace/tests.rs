//! ext-workspace-v1 as clients see it, in one process, and the snapshot of the model.
//!
//! [`TestState`] is a compositor with `wl_output`s and the real [`ExtWorkspaceState`]; the tests
//! hand it snapshots as Skarn's refresh would, and it records the requests every `commit` hands
//! to the handler. Clients are wayland-client connections over socket pairs, inserted with the
//! [`ClientState`] (and so the role) a real client would have, as in `src/foreign/tests.rs`. A
//! client logs every ext-workspace event it receives as a line of text: groups are named `g0`,
//! `g1`… in the order they were announced, workspaces by their `id`, outputs by their `wl_output`
//! name.
//!
//! What is covered: who sees the global, what a bind is told and in which order, the values of
//! regular and special workspaces, renames, workspaces that change output or go, outputs that go
//! and outputs bound late, requests batched until `commit` and dropped on removed objects, and
//! `stop`.

use std::{collections::HashMap, os::unix::net::UnixStream};

use smithay::{
    output::{Output, PhysicalProperties, Subpixel},
    reexports::wayland_server::{
        backend::{ClientData, GlobalId},
        protocol::{wl_output::WlOutput as ServerOutput, wl_surface::WlSurface},
        Client, Display,
    },
    utils::Rectangle,
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        output::OutputHandler,
        security_context::SecurityContext,
    },
};
use wayland_client::{
    backend::ObjectId,
    event_created_child,
    protocol::{
        wl_callback::WlCallback,
        wl_output::{self, WlOutput},
        wl_registry::{self, WlRegistry},
    },
    Connection, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
    ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};

use super::{
    model::{WorkspaceId, WorkspaceSet},
    protocol::{
        snapshot_of, ExtWorkspaceHandler, ExtWorkspaceState, Snapshot, WorkspaceRequest, WorkspaceView, CAP_ACTIVATE,
        CAP_ASSIGN, CAP_DEACTIVATE, STATE_ACTIVE, STATE_HIDDEN, STATE_URGENT,
    },
    reference::WorkspaceTarget,
};
use crate::{
    capture::policy::{client_class, may_manage_windows},
    client::{test_client, ClientRole, ClientState, ForeignClientData},
};

const INTERFACE: &str = "ext_workspace_manager_v1";

/*
 * The snapshot of the model
 */

#[test]
fn the_snapshot_describes_regular_and_special_workspaces() {
    let mut set = WorkspaceSet::<u32>::new(Default::default(), Vec::new());
    set.output_added("DP-1", Rectangle::new((0, 0).into(), (1920, 1080).into()));
    set.output_added("DP-2", Rectangle::new((1920, 0).into(), (1920, 1080).into()));
    let slot = |set: &WorkspaceSet<u32>, output: &str| set.slot(output).unwrap().clone();
    let (one, two) = (slot(&set, "DP-1").active, slot(&set, "DP-2").active);
    // Workspace 3, hidden on DP-1, with an urgent window.
    set.focus_output("DP-1").unwrap();
    set.focus(&WorkspaceTarget::Ref(skarn_ipc::WorkspaceRef::Number(3)))
        .unwrap();
    let three = slot(&set, "DP-1").active;
    set.focus(&WorkspaceTarget::Id(one)).unwrap();
    set.add_window(7, one, None);
    set.add_window(8, three, Some((0, 0).into()));
    set.rename(one, Some("web".into())).unwrap();
    set.toggle_special("magic").unwrap();
    let magic = slot(&set, "DP-1").special.unwrap();
    set.add_window(9, magic, None);
    set.check().unwrap();

    let snapshot = snapshot_of(&set, |window| *window == 8);
    assert_eq!(snapshot.groups, ["DP-1", "DP-2"]);
    let view = |id: WorkspaceId| snapshot.workspaces.iter().find(|view| view.id == id).unwrap();
    assert_eq!(
        view(one),
        &WorkspaceView {
            id: one,
            ext_id: "1".into(),
            name: "web".into(),
            coordinates: Some(vec![1]),
            state: STATE_ACTIVE,
            capabilities: CAP_ACTIVATE | CAP_ASSIGN,
            group: Some("DP-1".into()),
        }
    );
    assert_eq!(
        (view(two).ext_id.as_str(), view(two).name.as_str(), view(two).state),
        ("2", "2", STATE_ACTIVE)
    );
    assert_eq!(view(two).group.as_deref(), Some("DP-2"));
    assert_eq!(
        (
            view(three).name.as_str(),
            view(three).coordinates.clone(),
            view(three).state
        ),
        ("3", Some(vec![3]), STATE_URGENT)
    );
    assert_eq!(
        view(magic),
        &WorkspaceView {
            id: magic,
            ext_id: "special:magic".into(),
            name: "magic".into(),
            coordinates: None,
            state: STATE_HIDDEN | STATE_ACTIVE,
            capabilities: CAP_ACTIVATE | CAP_DEACTIVATE | CAP_ASSIGN,
            group: Some("DP-1".into()),
        }
    );
    // Creation order.
    let order: Vec<&str> = snapshot.workspaces.iter().map(|view| view.ext_id.as_str()).collect();
    assert_eq!(order, ["1", "2", "3", "special:magic"]);

    // A hidden special workspace stays `hidden`, without `active`.
    set.toggle_special("magic").unwrap();
    let snapshot = snapshot_of(&set, |_| false);
    let magic_view = snapshot.workspaces.iter().find(|view| view.id == magic).unwrap();
    assert_eq!(magic_view.state, STATE_HIDDEN);
}

#[test]
fn workspaces_without_an_output_are_in_no_group() {
    let mut set = WorkspaceSet::<u32>::new(Default::default(), Vec::new());
    set.output_added("DP-1", Rectangle::new((0, 0).into(), (1920, 1080).into()));
    let one = set.slot("DP-1").unwrap().active;
    set.add_window(1, one, None);
    set.output_removed("DP-1");
    let snapshot = snapshot_of(&set, |_| false);
    assert!(snapshot.groups.is_empty());
    assert_eq!(snapshot.workspaces.len(), 1);
    assert_eq!(snapshot.workspaces[0].group, None);
    assert_eq!(snapshot.workspaces[0].state & STATE_ACTIVE, 0);
}

/*
 * The compositor
 */

/// A compositor with `wl_output`s and ext-workspace (and surfaces, which `wl_output` needs).
struct TestState {
    compositor: CompositorState,
    ext: ExtWorkspaceState,
    outputs: Vec<(Output, GlobalId)>,
    /// What every `commit` handed over, in order.
    commits: Vec<Vec<WorkspaceRequest>>,
}

impl ExtWorkspaceHandler for TestState {
    fn ext_workspace_state(&mut self) -> &mut ExtWorkspaceState {
        &mut self.ext
    }

    fn ext_workspace_commit(&mut self, requests: Vec<WorkspaceRequest>) {
        self.commits.push(requests);
    }

    fn ext_workspace_outputs(&self, output: &str, client: &Client) -> Vec<ServerOutput> {
        self.outputs
            .iter()
            .find(|(candidate, _)| candidate.name() == output)
            .map(|(output, _)| output.client_outputs(client).collect())
            .unwrap_or_default()
    }
}
crate::delegate_ext_workspace!(TestState);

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

    fn commit(&mut self, _surface: &WlSurface) {}
}
crate::dispatch::delegate_compositor!(TestState);

impl OutputHandler for TestState {
    fn output_bound(&mut self, output: Output, wl_output: ServerOutput) {
        self.ext.output_bound(&output.name(), &wl_output);
    }
}
crate::dispatch::delegate_output!(TestState);

/// The display serving [`TestState`].
struct Harness {
    display: Display<TestState>,
    state: TestState,
}

impl Harness {
    /// A compositor with the outputs `outputs`.
    fn new(outputs: &[&str]) -> Self {
        let display = Display::<TestState>::new().unwrap();
        let dh = display.handle();
        let compositor = CompositorState::new::<TestState>(&dh);
        let ext = ExtWorkspaceState::new::<TestState>(&dh, |client: &Client| may_manage_windows(client_class(client)));
        let mut harness = Harness {
            display,
            state: TestState {
                compositor,
                ext,
                outputs: Vec::new(),
                commits: Vec::new(),
            },
        };
        for output in outputs {
            harness.add_output(output);
        }
        harness
    }

    fn add_output(&mut self, name: &str) {
        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
            serial_number: String::new(),
        };
        let output = Output::new(name.into(), physical);
        let global = output.create_global::<TestState>(&self.display.handle());
        self.state.outputs.push((output, global));
    }

    fn remove_output(&mut self, name: &str) {
        let index = self
            .state
            .outputs
            .iter()
            .position(|(output, _)| output.name() == name)
            .unwrap();
        let (_, global) = self.state.outputs.remove(index);
        self.display.handle().remove_global::<TestState>(global);
    }

    /// A client with `data` (its role).
    fn connect(&mut self, data: impl ClientData + 'static) -> Peer {
        let (client, stream) = test_client(&self.display, data);
        let mut peer = Peer::new(client, stream);
        peer.sync(self);
        peer
    }

    /// A regular client that bound every output, then the manager; its log starts empty.
    fn bar(&mut self) -> Peer {
        let mut peer = self.connect(ClientState::default());
        peer.bind_outputs();
        peer.sync(self);
        peer.bind_manager();
        peer.sync(self);
        peer
    }

    /// What Skarn's refresh does with a new snapshot.
    fn update(&mut self, snapshot: Snapshot) {
        ExtWorkspaceState::update(&mut self.state, snapshot);
        self.display.flush_clients().unwrap();
    }

    /// Handles what the clients sent and sends the answers.
    fn dispatch(&mut self) {
        self.display.dispatch_clients(&mut self.state).unwrap();
        self.display.flush_clients().unwrap();
    }

    fn commits(&mut self) -> Vec<Vec<WorkspaceRequest>> {
        std::mem::take(&mut self.state.commits)
    }
}

/*
 * Snapshots by hand
 */

fn regular(id: u64, number: u32, name: &str, state: u32, group: Option<&str>) -> WorkspaceView {
    WorkspaceView {
        id: WorkspaceId(id),
        ext_id: number.to_string(),
        name: name.into(),
        coordinates: Some(vec![number]),
        state,
        capabilities: CAP_ACTIVATE | CAP_ASSIGN,
        group: group.map(Into::into),
    }
}

fn special(id: u64, name: &str, state: u32, group: Option<&str>) -> WorkspaceView {
    WorkspaceView {
        id: WorkspaceId(id),
        ext_id: format!("special:{name}"),
        name: name.into(),
        coordinates: None,
        state: STATE_HIDDEN | state,
        capabilities: CAP_ACTIVATE | CAP_DEACTIVATE | CAP_ASSIGN,
        group: group.map(Into::into),
    }
}

/// Two outputs: 1 (named "web") and 3 on DP-1, 2 on DP-2, the special workspace "magic" shown on
/// DP-1, and workspace 3 urgent.
fn two_outputs() -> Snapshot {
    Snapshot {
        groups: vec!["DP-1".into(), "DP-2".into()],
        workspaces: vec![
            regular(1, 1, "web", STATE_ACTIVE, Some("DP-1")),
            regular(2, 2, "2", STATE_ACTIVE, Some("DP-2")),
            regular(3, 3, "3", STATE_URGENT, Some("DP-1")),
            special(4, "magic", STATE_ACTIVE, Some("DP-1")),
        ],
    }
}

/// `snapshot` with `edit` applied to the workspace `id`.
fn edited(mut snapshot: Snapshot, id: u64, edit: impl FnOnce(&mut WorkspaceView)) -> Snapshot {
    edit(
        snapshot
            .workspaces
            .iter_mut()
            .find(|view| view.id == WorkspaceId(id))
            .unwrap(),
    );
    snapshot
}

/*
 * The clients
 */

/// What a client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// `wl_output` → its name.
    output_names: HashMap<ObjectId, String>,
    /// Group → `g0`, `g1`… in the order announced.
    groups: HashMap<ObjectId, String>,
    group_handles: HashMap<String, ExtWorkspaceGroupHandleV1>,
    /// Workspace → its `id`.
    workspaces: HashMap<ObjectId, String>,
    workspace_handles: HashMap<String, ExtWorkspaceHandleV1>,
    log: Vec<String>,
}

impl Seen {
    fn output(&self, output: &WlOutput) -> String {
        self.output_names
            .get(&output.id())
            .cloned()
            .unwrap_or_else(|| "?".into())
    }

    fn group(&self, group: &ExtWorkspaceGroupHandleV1) -> String {
        self.groups.get(&group.id()).cloned().unwrap_or_else(|| "?".into())
    }

    fn workspace(&self, workspace: &ExtWorkspaceHandleV1) -> String {
        self.workspaces
            .get(&workspace.id())
            .cloned()
            .unwrap_or_else(|| "?".into())
    }
}

fn bits<T: Into<u32>>(value: WEnum<T>) -> u32 {
    match value {
        WEnum::Value(value) => value.into(),
        WEnum::Unknown(value) => value,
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
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => seen.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => seen.globals.retain(|(other, _, _)| *other != name),
            _ => {}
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

impl wayland_client::Dispatch<WlOutput, ()> for Seen {
    fn event(
        seen: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            seen.output_names.insert(output.id(), name);
        }
    }
}

impl wayland_client::Dispatch<ExtWorkspaceManagerV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        _manager: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_workspace_manager_v1::Event;
        let line = match event {
            Event::WorkspaceGroup { workspace_group } => {
                let label = format!("g{}", seen.groups.len());
                seen.groups.insert(workspace_group.id(), label.clone());
                seen.group_handles.insert(label.clone(), workspace_group);
                format!("group {label}")
            }
            Event::Workspace { workspace } => {
                // Named by the `id` that follows.
                seen.workspace_handles
                    .insert(format!("{:?}", workspace.id()), workspace);
                "workspace".into()
            }
            Event::Done => "done".into(),
            Event::Finished => "finished".into(),
            _ => unreachable!("{event:?}"),
        };
        seen.log.push(line);
    }

    event_created_child!(Seen, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl wayland_client::Dispatch<ExtWorkspaceGroupHandleV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        group: &ExtWorkspaceGroupHandleV1,
        event: ext_workspace_group_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_workspace_group_handle_v1::Event;
        let label = seen.group(group);
        let line = match event {
            Event::Capabilities { capabilities } => format!("capabilities {}", bits(capabilities)),
            Event::OutputEnter { output } => format!("output_enter {}", seen.output(&output)),
            Event::OutputLeave { output } => format!("output_leave {}", seen.output(&output)),
            Event::WorkspaceEnter { workspace } => format!("workspace_enter {}", seen.workspace(&workspace)),
            Event::WorkspaceLeave { workspace } => format!("workspace_leave {}", seen.workspace(&workspace)),
            Event::Removed => "removed".into(),
            _ => unreachable!("{event:?}"),
        };
        seen.log.push(format!("{label} {line}"));
    }
}

impl wayland_client::Dispatch<ExtWorkspaceHandleV1, ()> for Seen {
    fn event(
        seen: &mut Self,
        workspace: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_workspace_handle_v1::Event;
        if let Event::Id { id } = &event {
            seen.workspaces.insert(workspace.id(), id.clone());
            let handle = seen.workspace_handles.remove(&format!("{:?}", workspace.id())).unwrap();
            seen.workspace_handles.insert(id.clone(), handle);
        }
        let label = seen.workspace(workspace);
        let line = match event {
            Event::Id { .. } => "id".into(),
            Event::Name { name } => format!("name {name}"),
            Event::Coordinates { coordinates } => {
                let values: Vec<u32> = coordinates
                    .chunks_exact(4)
                    .map(|bytes| u32::from_ne_bytes(bytes.try_into().unwrap()))
                    .collect();
                format!("coordinates {values:?}")
            }
            Event::State { state } => format!("state {}", bits(state)),
            Event::Capabilities { capabilities } => format!("capabilities {}", bits(capabilities)),
            Event::Removed => "removed".into(),
            _ => unreachable!("{event:?}"),
        };
        seen.log.push(format!("{label} {line}"));
    }
}

/// One client: its connection and what it received.
struct Peer {
    _client: Client,
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    manager: Option<ExtWorkspaceManagerV1>,
    outputs: Vec<WlOutput>,
}

impl Peer {
    fn new(client: Client, stream: UnixStream) -> Self {
        let conn = Connection::from_socket(stream).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        Peer {
            _client: client,
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            manager: None,
            outputs: Vec::new(),
        }
    }

    /// Sends what is queued and returns once everything the compositor answered has been
    /// dispatched.
    fn sync(&mut self, harness: &mut Harness) {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            let _ = self.conn.flush();
            harness.dispatch();
            match self.queue.blocking_dispatch(&mut self.seen) {
                Ok(_) => {}
                Err(DispatchError::Backend(_)) => panic!("the connection ended: {:?}", self.conn.protocol_error()),
                Err(err) => panic!("client dispatch: {err}"),
            }
            if self.seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn lists_manager(&self) -> bool {
        self.seen.globals.iter().any(|(_, interface, _)| interface == INTERFACE)
    }

    /// Binds every `wl_output` not bound yet, at version 4 (for their names).
    fn bind_outputs(&mut self) {
        let names: Vec<u32> = self
            .seen
            .globals
            .iter()
            .filter(|(_, interface, _)| interface == "wl_output")
            .map(|(name, _, _)| *name)
            .collect();
        for name in names.into_iter().skip(self.outputs.len()) {
            self.outputs.push(self.registry.bind(name, 4, &self.qh, ()));
        }
    }

    fn bind_manager(&mut self) {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, interface, _)| interface == INTERFACE)
            .expect("the manager is listed")
            .0;
        self.manager = Some(self.registry.bind(name, 1, &self.qh, ()));
    }

    fn manager(&self) -> &ExtWorkspaceManagerV1 {
        self.manager.as_ref().expect("the manager is bound")
    }

    /// The events received since the last call.
    fn log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.seen.log)
    }

    /// The workspace announced with `id`.
    fn workspace(&self, id: &str) -> &ExtWorkspaceHandleV1 {
        &self.seen.workspace_handles[id]
    }

    /// The group announced as `label`.
    fn group(&self, label: &str) -> &ExtWorkspaceGroupHandleV1 {
        &self.seen.group_handles[label]
    }
}

fn lines(expected: &[&str]) -> Vec<String> {
    expected.iter().map(|line| line.to_string()).collect()
}

/*
 * Who sees it
 */

#[test]
fn only_regular_clients_see_the_manager() {
    let mut harness = Harness::new(&["DP-1"]);
    let regular = harness.connect(ClientState::default());
    let sandboxed = ClientState::with_role(ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: None,
        creator_client_id: regular._client.id(),
    }));
    let portal = harness.connect(ClientState::with_role(ClientRole::Portal));
    let dialog = harness.connect(ClientState::with_role(ClientRole::PortalDialog { dialog: 1 }));
    let sandboxed = harness.connect(sandboxed);
    let xwayland = harness.connect(ForeignClientData);
    assert!(regular.lists_manager());
    for (peer, what) in [
        (&portal, "portal"),
        (&dialog, "dialog"),
        (&sandboxed, "sandboxed"),
        (&xwayland, "xwayland"),
    ] {
        assert!(!peer.lists_manager(), "{what} sees the manager");
    }
}

/*
 * What a bind is told
 */

#[test]
fn a_bind_is_told_the_groups_then_the_workspaces_then_where_they_are() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    assert_eq!(
        bar.log(),
        lines(&[
            "group g0",
            "g0 capabilities 0",
            "g0 output_enter DP-1",
            "group g1",
            "g1 capabilities 0",
            "g1 output_enter DP-2",
            "workspace",
            "1 id",
            "1 name web",
            "1 coordinates [1]",
            "1 state 1",
            "1 capabilities 9",
            "workspace",
            "2 id",
            "2 name 2",
            "2 coordinates [2]",
            "2 state 1",
            "2 capabilities 9",
            "workspace",
            "3 id",
            "3 name 3",
            "3 coordinates [3]",
            "3 state 2",
            "3 capabilities 9",
            "workspace",
            "special:magic id",
            "special:magic name magic",
            "special:magic state 5",
            "special:magic capabilities 11",
            "g0 workspace_enter 1",
            "g1 workspace_enter 2",
            "g0 workspace_enter 3",
            "g0 workspace_enter special:magic",
            "done",
        ])
    );
    assert_eq!(harness.state.ext.managers(), 1);
}

#[test]
fn a_bind_before_any_output_is_told_done() {
    let mut harness = Harness::new(&[]);
    let mut bar = harness.bar();
    assert_eq!(bar.log(), lines(&["done"]));
    // Workspaces without an output are in no group.
    harness.update(Snapshot {
        groups: Vec::new(),
        workspaces: vec![regular(1, 1, "1", 0, None)],
    });
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&[
            "workspace",
            "1 id",
            "1 name 1",
            "1 coordinates [1]",
            "1 state 0",
            "1 capabilities 9",
            "done"
        ])
    );
}

/*
 * Changes
 */

#[test]
fn nothing_is_sent_for_an_unchanged_snapshot() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    harness.update(two_outputs());
    bar.sync(&mut harness);
    assert!(bar.log().is_empty());
}

#[test]
fn a_rename_sends_the_name_and_done_only() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    harness.update(edited(two_outputs(), 3, |view| view.name = "mail".into()));
    bar.sync(&mut harness);
    assert_eq!(bar.log(), lines(&["3 name mail", "done"]));
}

#[test]
fn urgency_and_activity_change_the_state_only() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    let snapshot = edited(two_outputs(), 3, |view| view.state = STATE_ACTIVE);
    let snapshot = edited(snapshot, 1, |view| view.state = STATE_URGENT);
    let snapshot = edited(snapshot, 4, |view| view.state = STATE_HIDDEN);
    harness.update(snapshot);
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&["1 state 2", "3 state 1", "special:magic state 4", "done"])
    );
}

#[test]
fn a_workspace_pulled_to_another_output_leaves_and_enters_before_one_done() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    // Workspace 3 is shown on DP-2, where 2 is hidden.
    let snapshot = edited(two_outputs(), 3, |view| {
        view.group = Some("DP-2".into());
        view.state = STATE_ACTIVE;
    });
    harness.update(edited(snapshot, 2, |view| view.state = 0));
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&[
            "2 state 0",
            "3 state 1",
            "g0 workspace_leave 3",
            "g1 workspace_enter 3",
            "done"
        ])
    );
}

#[test]
fn a_destroyed_workspace_leaves_its_group_then_is_removed() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    let mut snapshot = two_outputs();
    snapshot.workspaces.retain(|view| view.ext_id != "3");
    harness.update(snapshot);
    bar.sync(&mut harness);
    assert_eq!(bar.log(), lines(&["g0 workspace_leave 3", "3 removed", "done"]));
}

#[test]
fn a_new_workspace_is_announced_then_enters_its_group() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    let mut snapshot = two_outputs();
    snapshot.workspaces.push(regular(5, 7, "7", 0, Some("DP-2")));
    harness.update(snapshot);
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&[
            "workspace",
            "7 id",
            "7 name 7",
            "7 coordinates [7]",
            "7 state 0",
            "7 capabilities 9",
            "g1 workspace_enter 7",
            "done"
        ])
    );
}

#[test]
fn a_removed_output_moves_its_workspaces_then_leaves_and_is_removed() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    harness.remove_output("DP-2");
    let mut snapshot = edited(two_outputs(), 2, |view| {
        view.group = Some("DP-1".into());
        view.state = 0;
    });
    snapshot.groups.retain(|group| group != "DP-2");
    harness.update(snapshot);
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&[
            "2 state 0",
            "g1 workspace_leave 2",
            "g0 workspace_enter 2",
            "g1 output_leave DP-2",
            "g1 removed",
            "done"
        ])
    );
}

#[test]
fn the_last_output_going_leaves_every_workspace_dangling() {
    let mut harness = Harness::new(&["DP-1"]);
    let snapshot = Snapshot {
        groups: vec!["DP-1".into()],
        workspaces: vec![regular(1, 1, "1", STATE_ACTIVE, Some("DP-1"))],
    };
    harness.update(snapshot);
    let mut bar = harness.bar();
    bar.log();
    harness.remove_output("DP-1");
    harness.update(Snapshot {
        groups: Vec::new(),
        workspaces: vec![regular(1, 1, "1", 0, None)],
    });
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&[
            "1 state 0",
            "g0 workspace_leave 1",
            "g0 output_leave DP-1",
            "g0 removed",
            "done"
        ])
    );
}

#[test]
fn a_wl_output_bound_late_enters_its_group() {
    let mut harness = Harness::new(&["DP-1"]);
    harness.update(Snapshot {
        groups: vec!["DP-1".into()],
        workspaces: Vec::new(),
    });
    // The manager first, the output after.
    let mut bar = harness.connect(ClientState::default());
    bar.bind_manager();
    bar.sync(&mut harness);
    assert_eq!(bar.log(), lines(&["group g0", "g0 capabilities 0", "done"]));
    bar.bind_outputs();
    bar.sync(&mut harness);
    assert_eq!(bar.log(), lines(&["g0 output_enter DP-1", "done"]));

    // A new output: bound before its group exists, it enters with the group.
    harness.add_output("HDMI-A-1");
    bar.sync(&mut harness);
    bar.bind_outputs();
    bar.sync(&mut harness);
    assert!(bar.log().is_empty());
    harness.update(Snapshot {
        groups: vec!["DP-1".into(), "HDMI-A-1".into()],
        workspaces: Vec::new(),
    });
    bar.sync(&mut harness);
    assert_eq!(
        bar.log(),
        lines(&["group g1", "g1 capabilities 0", "g1 output_enter HDMI-A-1", "done"])
    );

    // Another client's outputs are not this one's.
    let mut other = harness.bar();
    other.log();
    bar.sync(&mut harness);
    assert!(bar.log().is_empty());
}

/*
 * Requests
 */

#[test]
fn requests_wait_for_commit_and_arrive_in_order() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.workspace("2").activate();
    bar.workspace("special:magic").deactivate();
    bar.workspace("3").assign(bar.group("g1"));
    bar.workspace("1").remove();
    bar.sync(&mut harness);
    assert!(harness.commits().is_empty());

    bar.manager().commit();
    bar.sync(&mut harness);
    assert_eq!(
        harness.commits(),
        [vec![
            WorkspaceRequest::Activate(WorkspaceId(2)),
            WorkspaceRequest::Deactivate(WorkspaceId(4)),
            WorkspaceRequest::Assign(WorkspaceId(3), "DP-2".into()),
            WorkspaceRequest::Remove(WorkspaceId(1)),
        ]]
    );
    // A commit with nothing collected hands nothing over.
    bar.manager().commit();
    bar.sync(&mut harness);
    assert!(harness.commits().is_empty());
}

#[test]
fn each_manager_collects_its_own_requests() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut first = harness.bar();
    let mut second = harness.bar();
    first.workspace("2").activate();
    second.workspace("3").activate();
    first.sync(&mut harness);
    second.sync(&mut harness);
    second.manager().commit();
    second.sync(&mut harness);
    assert_eq!(harness.commits(), [vec![WorkspaceRequest::Activate(WorkspaceId(3))]]);
    first.manager().commit();
    first.sync(&mut harness);
    assert_eq!(harness.commits(), [vec![WorkspaceRequest::Activate(WorkspaceId(2))]]);
}

#[test]
fn requests_on_removed_objects_are_dropped() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    // Workspace 3 goes, and DP-2 with it (2 moves to DP-1).
    harness.remove_output("DP-2");
    let mut snapshot = edited(two_outputs(), 2, |view| view.group = Some("DP-1".into()));
    snapshot.groups.retain(|group| group != "DP-2");
    snapshot.workspaces.retain(|view| view.ext_id != "3");
    harness.update(snapshot);
    bar.sync(&mut harness);

    bar.workspace("3").activate();
    bar.workspace("1").assign(bar.group("g1"));
    bar.workspace("2").activate();
    bar.manager().commit();
    bar.sync(&mut harness);
    assert_eq!(harness.commits(), [vec![WorkspaceRequest::Activate(WorkspaceId(2))]]);
}

#[test]
fn stop_is_answered_with_finished_and_ends_the_updates() {
    let mut harness = Harness::new(&["DP-1", "DP-2"]);
    harness.update(two_outputs());
    let mut bar = harness.bar();
    bar.log();
    // Collected requests go with the manager.
    bar.workspace("2").activate();
    bar.manager().stop();
    bar.sync(&mut harness);
    assert_eq!(bar.log(), lines(&["finished"]));
    assert_eq!(harness.state.ext.managers(), 0);
    assert!(harness.commits().is_empty());

    harness.update(edited(two_outputs(), 3, |view| view.name = "mail".into()));
    bar.sync(&mut harness);
    assert!(bar.log().is_empty());
    // Its objects still exist, but nothing collects their requests.
    bar.workspace("3").activate();
    bar.sync(&mut harness);
    assert!(harness.commits().is_empty());
}

#[test]
fn a_client_that_goes_away_takes_its_manager() {
    let mut harness = Harness::new(&["DP-1"]);
    let bar = harness.bar();
    let mut other = harness.bar();
    assert_eq!(harness.state.ext.managers(), 2);
    bar._client.kill(&harness.display.handle(), wayland_server_error());
    // wayland-server lets a killed client go on the next dispatch that reads a request.
    other.sync(&mut harness);
    assert_eq!(harness.state.ext.managers(), 1);
}

fn wayland_server_error() -> smithay::reexports::wayland_server::backend::protocol::ProtocolError {
    smithay::reexports::wayland_server::backend::protocol::ProtocolError {
        code: 0,
        object_id: 1,
        object_interface: "wl_display".into(),
        message: "test".into(),
    }
}

/*
 * On a whole compositor
 */

mod skarn {
    use super::super::protocol::{ExtWorkspaceHandler, WorkspaceRequest, STATE_ACTIVE, STATE_HIDDEN};
    use crate::{
        input::seat_tests::Harness,
        ipc::actions::{ActionContext, ActionStart},
        state::Skarn,
    };

    fn run(harness: &mut Harness, action: &str) {
        let action: skarn_ipc::Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(Ok(_)) => {}
            ActionStart::Done(Err(err)) => panic!("{action:?}: {}", err.message),
            ActionStart::Pending(_) => panic!("{action:?} answers at once"),
        }
    }

    /// The model's workspace `reference`.
    fn id(state: &Skarn, reference: &str) -> super::WorkspaceId {
        let set = &state.workspaces.set;
        set.iter()
            .find(|ws| ws.reference().to_string() == reference)
            .unwrap_or_else(|| panic!("no workspace {reference}"))
            .id
    }

    /// The references `output` shows: its regular workspace, and the special one over it.
    fn shown(state: &Skarn, output: &str) -> (String, Option<String>) {
        let set = &state.workspaces.set;
        let slot = set.slot(output).unwrap();
        let name = |id| set.get(id).unwrap().reference().to_string();
        (name(slot.active), slot.special.map(name))
    }

    #[test]
    fn requests_act_on_the_model_and_mark_the_protocol() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        harness.add_output("B", (1920, 1080), (1920, 0));
        // Workspace 3 exists (hidden, on A), and the special workspace "magic" is shown on A.
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        run(&mut harness, r#"{"focus-workspace": 1}"#);
        run(&mut harness, r#"{"toggle-special-workspace": "magic"}"#);
        harness.state.workspace_protocol_refresh();
        assert!(!harness.state.workspaces.protocol_dirty);
        let (three, magic) = (id(&harness.state, "3"), id(&harness.state, "special:magic"));

        harness.state.ext_workspace_commit(vec![
            WorkspaceRequest::Activate(three),
            WorkspaceRequest::Deactivate(magic),
        ]);
        assert_eq!(shown(&harness.state, "A"), ("3".into(), None));
        assert!(harness.state.workspaces.protocol_dirty, "the clients hear of it");
        let snapshot = harness.state.ext_workspace_snapshot();
        let state = |ext_id: &str| {
            snapshot
                .workspaces
                .iter()
                .find(|view| view.ext_id == ext_id)
                .unwrap()
                .state
        };
        assert_eq!(
            (state("1"), state("3"), state("special:magic")),
            (0, STATE_ACTIVE, STATE_HIDDEN)
        );

        // `assign` moves the shown workspace 3 to B, where it is shown; A falls back.
        harness
            .state
            .ext_workspace_commit(vec![WorkspaceRequest::Assign(three, "B".into())]);
        assert_eq!(shown(&harness.state, "B"), ("3".into(), None));
        assert_eq!(shown(&harness.state, "A").0, "1");
        // A deactivated regular workspace, an output that is gone and `remove` change nothing.
        harness.state.ext_workspace_commit(vec![
            WorkspaceRequest::Deactivate(three),
            WorkspaceRequest::Assign(three, "HDMI-A-1".into()),
            WorkspaceRequest::Remove(three),
        ]);
        assert_eq!(shown(&harness.state, "B"), ("3".into(), None));
        let snapshot = harness.state.ext_workspace_snapshot();
        let three_view = snapshot.workspaces.iter().find(|view| view.ext_id == "3").unwrap();
        assert_eq!(three_view.group.as_deref(), Some("B"));
        harness.state.workspaces.set.check().unwrap();
    }
}
