//! Workspaces: numbered and special (scratchpad) virtual desktops, global and each on one
//! output (01 §3).
//!
//! The pure model lives in [`model`] (generic over its window type, so it is tested without a
//! compositor), references are resolved in [`reference`], and `[workspaces]` is [`config`].
//! [`WorkspaceState`] is the compositor's copy of the model, and the read accessors below are
//! what the rest of Skarn (the IPC, the screenshots, the shell protocols) asks about workspaces
//! (contract A14).
//!
//! The compositor side is [`shell`]: it feeds the model the outputs (hotplug and layout) and the
//! windows ([`Skarn::assign_workspace`]), and applies what the model's operations return
//! ([`Skarn::apply_workspace_changes`], the only place that maps and unmaps the windows of a
//! workspace shown or hidden). [`actions`] runs the workspace and output actions for
//! [`Skarn::run_action`].
//!
//! Every managed window is a member of exactly one workspace. The space holds the windows of the
//! workspaces the outputs show; the others are *parked*: out of the space, their position kept in
//! the model relative to the origin of their workspace's output, so that a workspace shown on
//! another output keeps its layout. [`Skarn::map_window`] knows this: a parked window that moves
//! (a client placing itself, an X11 configure) moves where it is parked instead of appearing.
//! While a window is parked, the geometry it returns to from maximized or fullscreen is kept
//! relative to that origin as well ([`crate::shell::shift_saved_geometry`]).

// Parts of the model and of the read accessors are for the shell protocols (ext-workspace,
// wlr-foreign-toplevel-management) and the capture of hidden windows, which come after this.
#![allow(dead_code)]

pub mod actions;
pub mod config;
pub mod model;
pub mod protocol;
pub mod reference;
#[cfg(test)]
mod seat_tests;
pub mod shell;
#[cfg(test)]
mod tests;

use smithay::{
    desktop::{Space, Window},
    output::Output,
    reexports::wayland_server::{protocol::wl_output::WlOutput, Client, DisplayHandle},
    utils::{Logical, Point},
};
use tracing::debug;

use crate::{
    capture::policy::{client_class, may_manage_windows},
    state::Skarn,
};
use protocol::{ExtWorkspaceHandler, ExtWorkspaceState, Snapshot, WorkspaceRequest};

pub use config::WorkspacesConfig;
pub use model::{WorkspaceId, WorkspaceSet};
pub use shell::ActivationSource;

/// The compositor's workspaces.
#[derive(Debug)]
pub struct WorkspaceState {
    /// The model, over Skarn's windows.
    pub(crate) set: WorkspaceSet<Window>,
    /// The `[workspaces]` the model was given last ([`Skarn::sync_workspaces_config`]).
    config: WorkspacesConfig,
    /// The output the pointer was on at the last motion: the focused output follows the pointer
    /// only when it crosses onto another one, so a motion costs one comparison.
    pointer_output: Option<Output>,
    /// A window joined or left a workspace since the last [`Skarn::workspace_refresh`], which
    /// destroys the workspaces left empty and tells the listeners.
    dirty: bool,
    /// ext-workspace-v1 ([`protocol`]).
    protocol: ExtWorkspaceState,
    /// The model, an output or an urgency changed since ext-workspace's clients were told last
    /// ([`Skarn::workspace_protocol_refresh`]).
    protocol_dirty: bool,
}

impl WorkspaceState {
    /// The model with the persistent workspaces of `config`'s rules, and the ext-workspace
    /// global, which only regular clients see (01 §15).
    pub fn new(dh: &DisplayHandle, config: &WorkspacesConfig) -> Self {
        let protocol = ExtWorkspaceState::new::<Skarn>(dh, |client: &Client| may_manage_windows(client_class(client)));
        WorkspaceState {
            set: WorkspaceSet::new(config.behaviour(), config.rules()),
            config: config.clone(),
            pointer_output: None,
            dirty: false,
            protocol,
            protocol_dirty: true,
        }
    }
}

/// Where a window is, as far as workspaces go.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowPlacement {
    pub workspace: Option<WorkspaceId>,
    /// Visible: the output its centre is on; else its workspace's output.
    pub output: Option<Output>,
    /// In the space.
    pub visible: bool,
    pub minimized: bool,
    /// A member of a hidden workspace (and not minimized).
    pub hidden: bool,
}

/// A workspace, for the IPC and the shell protocols.
#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceInfo<W = Window> {
    pub id: WorkspaceId,
    pub number: Option<u32>,
    pub name: Option<String>,
    pub special: bool,
    /// `"3"`, `"special:magic"`: the IPC's id and what ext-workspace sends as `id`.
    pub reference: String,
    pub output: Option<String>,
    /// Regular: active on its output; special: shown.
    pub active: bool,
    /// Shown on the focused output and holding its keyboard focus: a shown special workspace
    /// is focused, the regular one under it is not.
    pub focused: bool,
    /// A member asks for attention.
    pub urgent: bool,
    pub persistent: bool,
    /// Members, minimized ones included.
    pub windows: usize,
    pub fullscreen: bool,
    pub last_focus: Option<W>,
}

/// The workspaces of `set` described, in creation order; `urgent` says which windows ask for
/// attention.
pub fn workspace_infos_of<W: Clone + PartialEq>(
    set: &WorkspaceSet<W>,
    urgent: impl Fn(&W) -> bool,
) -> Vec<WorkspaceInfo<W>> {
    let focused = set.focused_output().and_then(|output| set.slot(output));
    set.iter()
        .map(|ws| WorkspaceInfo {
            id: ws.id,
            number: ws.number(),
            name: ws.name.clone(),
            special: ws.is_special(),
            reference: ws.reference().to_string(),
            output: ws.output.clone(),
            active: set.is_visible(ws.id),
            focused: focused.is_some_and(|slot| slot.special.unwrap_or(slot.active) == ws.id),
            urgent: ws.members.iter().any(|member| urgent(&member.window)),
            persistent: ws.persistent,
            windows: ws.members.len(),
            fullscreen: ws.fullscreen.is_some(),
            last_focus: ws.last_focus.clone(),
        })
        .collect()
}

/// Every managed window, without duplicates: the space's (bottom → top, override-redirect
/// windows included), then the parked windows of hidden workspaces (by workspace, bottom →
/// top), then the minimized ones (01 §3.16).
pub fn managed_windows_of<'a, W: Clone + PartialEq + 'a>(
    space: impl Iterator<Item = &'a W> + 'a,
    set: &'a WorkspaceSet<W>,
    minimized: impl Iterator<Item = &'a W> + 'a,
) -> impl Iterator<Item = &'a W> + 'a {
    let parked = set
        .iter()
        .flat_map(|ws| &ws.members)
        .filter(|member| member.parked.is_some() && !member.minimized)
        .map(|member| &member.window);
    space.chain(parked).chain(minimized)
}

/// The focused output: the model's, else (while the model knows no output, which only a
/// compositor that was never told of one has) the output under `pointer`, else the first one.
pub fn focused_output_in(space: &Space<Window>, model: Option<&str>, pointer: Point<f64, Logical>) -> Option<Output> {
    let named = |name: &str| space.outputs().find(|output| output.name() == name).cloned();
    model
        .and_then(named)
        .or_else(|| space.output_under(pointer).next().cloned())
        .or_else(|| space.outputs().next().cloned())
}

impl Skarn {
    /// Every managed window: mapped, on a hidden workspace or minimized (01 §3.16).
    pub fn managed_windows(&self) -> impl Iterator<Item = &Window> + '_ {
        managed_windows_of(
            self.space.elements(),
            &self.workspaces.set,
            self.minimized.iter().map(|minimized| &minimized.window),
        )
    }

    /// The workspace `window` is a member of.
    pub fn window_workspace(&self, window: &Window) -> Option<WorkspaceId> {
        self.workspaces.set.workspace_of(window)
    }

    /// The output workspace `id` is on; `None` while no output is connected.
    pub fn workspace_output(&self, id: WorkspaceId) -> Option<Output> {
        let name = self.workspaces.set.get(id)?.output.as_deref()?;
        self.space.outputs().find(|output| output.name() == name).cloned()
    }

    /// The output actions without an output act on (01 W10).
    pub fn focused_output(&self) -> Option<Output> {
        focused_output_in(
            &self.space,
            self.workspaces.set.focused_output(),
            self.pointer.current_location(),
        )
    }

    /// The regular workspace `output` shows and the special workspace shown over it.
    pub fn shown_workspaces(&self, output: &Output) -> (Option<WorkspaceId>, Option<WorkspaceId>) {
        match self.workspaces.set.slot(&output.name()) {
            Some(slot) => (Some(slot.active), slot.special),
            None => (None, None),
        }
    }

    /// Where `window` is.
    pub fn window_placement(&self, window: &Window) -> WindowPlacement {
        let set = &self.workspaces.set;
        let workspace = set.workspace_of(window);
        let minimized = self.minimized.iter().any(|minimized| minimized.window == *window);
        let geometry = self.space.element_geometry(window);
        let output = match geometry {
            Some(geometry) => {
                let centre = geometry.loc + geometry.size.downscale(2).to_point();
                self.space.output_under(centre.to_f64()).next().cloned()
            }
            None => workspace.and_then(|id| self.workspace_output(id)),
        };
        WindowPlacement {
            workspace,
            output,
            visible: geometry.is_some(),
            minimized,
            hidden: !minimized && set.is_hidden_member(window),
        }
    }

    /// Every workspace, for the IPC and ext-workspace.
    pub fn workspace_infos(&self) -> Vec<WorkspaceInfo> {
        workspace_infos_of(&self.workspaces.set, crate::window::is_urgent)
    }

    /// What ext-workspace's clients are told of the model.
    pub fn ext_workspace_snapshot(&self) -> Snapshot {
        protocol::snapshot_of(&self.workspaces.set, crate::window::is_urgent)
    }

    /// ext-workspace's clients must hear of a change (the model, an output, an urgency): sent by
    /// the next [`Skarn::workspace_protocol_refresh`], once however many changes come in a turn.
    pub(crate) fn workspace_protocol_changed(&mut self) {
        self.workspaces.protocol_dirty = true;
    }

    /// Once per main-loop turn, after everything that changes workspaces this turn: sends
    /// ext-workspace's clients what changed. Nothing when nothing did.
    pub(crate) fn workspace_protocol_refresh(&mut self) {
        if !std::mem::take(&mut self.workspaces.protocol_dirty) {
            return;
        }
        let snapshot = self.ext_workspace_snapshot();
        ExtWorkspaceState::update(self, snapshot);
    }

    /// A client bound `wl_output` of `output` (the `on_output_bound` hook).
    pub(crate) fn workspace_output_bound(&mut self, output: &Output, wl_output: &WlOutput) {
        self.workspaces.protocol.output_bound(&output.name(), wl_output);
    }
}

impl ExtWorkspaceHandler for Skarn {
    fn ext_workspace_state(&mut self) -> &mut ExtWorkspaceState {
        &mut self.workspaces.protocol
    }

    /// Applies each request to the model as 01 §5.4 says; what changes goes out in this turn's
    /// refresh. A request that cannot be honoured (its output went) is ignored: the protocol has
    /// no error reply.
    fn ext_workspace_commit(&mut self, requests: Vec<WorkspaceRequest>) {
        for request in requests {
            let changes = match &request {
                // A regular workspace is shown on its own output (it is in that output's group,
                // so nothing is pulled); the keyboard follows only on the focused output.
                WorkspaceRequest::Activate(id) => Ok(self.workspaces.set.show(*id)),
                // Only special workspaces advertise it; the model ignores it for the others.
                WorkspaceRequest::Deactivate(id) => Ok(self.workspaces.set.hide_special(*id)),
                WorkspaceRequest::Assign(id, output) => self.workspaces.set.move_to_output(*id, output),
                // Not advertised: workspaces are destroyed when they are empty and hidden.
                WorkspaceRequest::Remove(_) => continue,
            };
            match changes {
                Ok(changes) => self.apply_workspace_changes(changes),
                Err(err) => debug!(?request, "ext-workspace: request ignored: {err}"),
            }
        }
    }

    fn ext_workspace_outputs(&self, output: &str, client: &Client) -> Vec<WlOutput> {
        self.space
            .outputs()
            .find(|candidate| candidate.name() == output)
            .map(|output| output.client_outputs(client).collect())
            .unwrap_or_default()
    }
}
crate::delegate_ext_workspace!(Skarn);

#[cfg(test)]
mod accessor_tests {
    use smithay::{
        output::{PhysicalProperties, Subpixel},
        utils::Rectangle,
    };

    use super::reference::WorkspaceTarget;
    use super::*;

    fn output(name: &str) -> Output {
        let physical = PhysicalProperties {
            size: (600, 340).into(),
            subpixel: Subpixel::Unknown,
            make: "Skarn".into(),
            model: "Test".into(),
        };
        let output = Output::new(name.into(), physical);
        let mode = smithay::output::Mode {
            size: (1920, 1080).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, None);
        output.set_preferred(mode);
        output
    }

    #[test]
    fn an_empty_model_focuses_the_output_under_the_pointer() {
        let mut space = Space::<Window>::default();
        assert_eq!(focused_output_in(&space, None, (10.0, 10.0).into()), None);
        let (left, right) = (output("DP-1"), output("DP-2"));
        space.map_output(&left, (0, 0));
        space.map_output(&right, (1920, 0));
        let set = WorkspaceSet::<Window>::new(Default::default(), Vec::new());
        assert_eq!(set.focused_output(), None);
        assert_eq!(
            focused_output_in(&space, set.focused_output(), (2000.0, 10.0).into()),
            Some(right.clone())
        );
        assert_eq!(
            focused_output_in(&space, set.focused_output(), (10.0, 10.0).into()),
            Some(left.clone())
        );
        // Off every output (it cannot be, but the answer stays an output).
        assert_eq!(
            focused_output_in(&space, None, (-50.0, -50.0).into()),
            Some(left.clone())
        );
        // Once the model knows the outputs, its focused output wins over the pointer.
        assert_eq!(
            focused_output_in(&space, Some("DP-2"), (10.0, 10.0).into()),
            Some(right)
        );
        // A name the space does not know falls back to the pointer.
        assert_eq!(
            focused_output_in(&space, Some("HDMI-A-1"), (10.0, 10.0).into()),
            Some(left)
        );
    }

    #[test]
    fn an_empty_model_manages_the_space_and_the_minimized_windows() {
        let set = WorkspaceSet::<u32>::new(Default::default(), Vec::new());
        let (space, minimized) = ([1, 2, 3], [7, 8]);
        let managed: Vec<u32> = managed_windows_of(space.iter(), &set, minimized.iter())
            .copied()
            .collect();
        assert_eq!(managed, [1, 2, 3, 7, 8]);
        assert!(workspace_infos_of(&set, |_| false).is_empty());
    }

    #[test]
    fn hidden_windows_are_managed_once() {
        let mut set = WorkspaceSet::<u32>::new(Default::default(), Vec::new());
        set.output_added("DP-1", Rectangle::new((0, 0).into(), (1920, 1080).into()));
        let one = set.focused_output().and_then(|output| set.slot(output)).unwrap().active;
        set.add_window(1, one, None);
        set.add_window(2, one, None);
        set.minimize(&2, (5, 5).into());
        // Workspace 2 (hidden) with window 3.
        let changes = set
            .focus(&WorkspaceTarget::Ref(skarn_ipc::WorkspaceRef::Number(2)))
            .unwrap();
        for change in &changes {
            if let model::Change::Hide { workspace, .. } = change {
                set.park(*workspace, &1, (10, 10).into());
            }
        }
        let two = set.focused_output().and_then(|output| set.slot(output)).unwrap().active;
        set.add_window(3, two, None);
        let back = set.focus(&WorkspaceTarget::Id(one)).unwrap();
        for change in &back {
            if let model::Change::Hide { workspace, .. } = change {
                set.park(*workspace, &3, (0, 0).into());
            }
            if let model::Change::Show { workspace, .. } = change {
                set.unpark(*workspace);
            }
        }
        set.check().unwrap();
        // The space holds 1, window 3 is parked on the hidden workspace 2, window 2 is minimized.
        let managed: Vec<u32> = managed_windows_of([1].iter(), &set, [2].iter()).copied().collect();
        assert_eq!(managed, [1, 3, 2]);
        assert!(set.is_hidden_member(&3));
        assert!(!set.is_hidden_member(&2) && !set.is_hidden_member(&1));

        let infos = workspace_infos_of(&set, |window| *window == 3);
        assert_eq!(infos.len(), 2);
        let (first, second) = (&infos[0], &infos[1]);
        assert_eq!(
            (first.reference.as_str(), first.active, first.focused, first.windows),
            ("1", true, true, 2)
        );
        assert_eq!(
            (second.reference.as_str(), second.active, second.focused, second.urgent),
            ("2", false, false, true)
        );
        assert!(!first.urgent && !first.special && first.number == Some(1));
        assert_eq!(first.output.as_deref(), Some("DP-1"));
    }
}
