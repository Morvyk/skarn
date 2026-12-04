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
//! relative to that origin as well ([`crate::shell::shift_saved_geometry`]). A parked Wayland
//! window is told `suspended` while nothing captures it (with `[workspaces] suspend_hidden`,
//! [`Skarn::hidden_suspension_refresh`]); the capture draws it where it is parked (01 §3.14).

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
    utils::{IsAlive, Logical, Point},
};
use tracing::debug;

use crate::{
    capture::policy::{client_class, may_manage_windows},
    state::Skarn,
    window as win,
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
    /// The windows Skarn told `suspended` for being on a hidden workspace
    /// ([`Skarn::hidden_suspension_refresh`]): only those are resumed when they are shown or
    /// captured, so that the state a minimize set is never taken back here.
    suspended: Vec<Window>,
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
            suspended: Vec::new(),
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

/// Whether a window on a hidden workspace is told `suspended` for being hidden (01 W4, §3.14):
/// with `[workspaces] suspend_hidden`, while nothing captures it (a capture needs it drawing, and
/// its first frame is then the last buffer it committed). A minimized window is not decided
/// here: minimizing suspends it and restoring resumes it. An X11 window never is, as
/// suspending it sets `_NET_WM_STATE_HIDDEN`, which says minimized.
pub fn suspended_while_hidden(suspend_hidden: bool, captured: bool, minimized: bool, x11: bool) -> bool {
    suspend_hidden && !captured && !minimized && !x11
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

    /// Whether anything captures `window` ([`crate::capture::CaptureState::is_window_captured`]):
    /// a window that is not listed (it has no buffer yet) cannot be.
    pub fn window_is_captured(&self, window: &Window) -> bool {
        self.capture
            .toplevels()
            .find(|toplevel| toplevel.window == window)
            .is_some_and(|toplevel| self.capture.is_window_captured(toplevel.identifier))
    }

    /// Once per main-loop turn, at the end of the capture pass (which knows what is captured
    /// now): the parked windows of hidden workspaces are told `suspended` or resumed as
    /// [`suspended_while_hidden`] says, and a window suspended here that was shown since (or
    /// minimized, closed) leaves the list; a shown one is resumed. A Wayland window gets the
    /// state in a configure; one that has not had its initial configure is left alone until it
    /// has. Without hidden windows, and none suspended, it costs one walk over the workspaces.
    pub(crate) fn hidden_suspension_refresh(&mut self) {
        let set = &self.workspaces.set;
        let hidden: Vec<Window> = set
            .iter()
            .filter(|ws| !set.is_visible(ws.id))
            .flat_map(|ws| &ws.members)
            .filter(|member| member.parked.is_some() && !member.minimized)
            .map(|member| member.window.clone())
            .collect();
        if hidden.is_empty() && self.workspaces.suspended.is_empty() {
            return;
        }
        let mut released = Vec::new();
        self.workspaces.suspended.retain(|window| {
            let kept = hidden.contains(window);
            if !kept {
                released.push(window.clone());
            }
            kept
        });
        for window in released {
            let minimized = self.minimized.iter().any(|minimized| minimized.window == window);
            if window.alive() && !minimized {
                debug!("a window no longer hidden is resumed");
                win::set_suspended(&window, false);
                win::send_configure(&window, false);
            }
        }
        let suspend_hidden = self.workspaces.config.suspend_hidden;
        for window in hidden {
            if !window.alive() {
                continue;
            }
            let x11 = window.x11_surface().is_some();
            let want = suspended_while_hidden(suspend_hidden, self.window_is_captured(&window), false, x11);
            let suspended = self.workspaces.suspended.contains(&window);
            if want == suspended {
                continue;
            }
            if want {
                if window
                    .toplevel()
                    .is_some_and(|toplevel| !toplevel.is_initial_configure_sent())
                {
                    continue;
                }
                debug!("a hidden window is suspended");
                self.workspaces.suspended.push(window.clone());
            } else {
                debug!("a hidden window is resumed: it is captured");
                self.workspaces.suspended.retain(|suspended| *suspended != window);
            }
            win::set_suspended(&window, want);
            win::send_configure(&window, false);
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
            serial_number: String::new(),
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

/// The capture of hidden windows (01 §3.14) on a whole compositor ([`crate::input::seat_tests`]'s
/// harness, which has no GPU: what is drawn is the GPU tests' part): where a parked window is for
/// the capture, where it gets its frame callbacks, and when it is suspended.
#[cfg(test)]
mod hidden_tests {
    use smithay::{
        reexports::{wayland_protocols::xdg::shell::server::xdg_toplevel, wayland_server::Resource},
        utils::Rectangle,
        wayland::seat::WaylandFocus,
    };

    use super::*;
    use crate::{
        capture::{toplevels::ToplevelId, CaptureSource, ThumbnailSpec},
        input::seat_tests::Harness,
        ipc::actions::{ActionContext, ActionStart},
    };

    /// Every combination: only a hidden Wayland window that nothing captures is suspended, and
    /// only while `suspend_hidden` asks for it.
    #[test]
    fn the_suspended_decision_table() {
        let mut suspended = Vec::new();
        for suspend_hidden in [false, true] {
            for captured in [false, true] {
                for minimized in [false, true] {
                    for x11 in [false, true] {
                        if suspended_while_hidden(suspend_hidden, captured, minimized, x11) {
                            suspended.push((suspend_hidden, captured, minimized, x11));
                        }
                    }
                }
            }
        }
        assert_eq!(suspended, [(true, false, false, false)]);
    }

    fn run(harness: &mut Harness, action: &str) {
        let action: skarn_ipc::Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(Ok(_)) => {}
            ActionStart::Done(Err(err)) => panic!("{action:?}: {}", err.message),
            ActionStart::Pending(_) => panic!("workspace actions answer at once"),
        }
    }

    /// Whether `window`'s pending state says `suspended`.
    fn suspended(window: &Window) -> bool {
        window
            .toplevel()
            .expect("a Wayland window")
            .with_pending_state(|state| state.states.contains(xdg_toplevel::State::Suspended))
    }

    /// The identifier the toplevel list gave `window`.
    fn identifier(state: &Skarn, window: &Window) -> ToplevelId {
        state
            .capture
            .toplevels()
            .find(|toplevel| toplevel.window == window)
            .map(|toplevel| toplevel.identifier.clone())
            .expect("the window is listed")
    }

    #[test]
    fn a_hidden_window_is_captured_where_it_is_parked_and_suspended_only_while_nothing_captures_it() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("A", (1920, 1080), (0, 0));
        harness.add_output("B", (1920, 1080), (1920, 0));
        let mut app = harness.connect();
        let toplevel = app.window(&mut harness, 300, 200);
        let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        let window = harness
            .state
            .managed_windows()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|surface| surface.id().protocol_id() == client_id)
            })
            .cloned()
            .expect("the window is managed");
        harness.state.capture_refresh();
        let id = identifier(&harness.state, &window);
        let shown = harness.state.window_place(&id).expect("placed");
        assert!(shown.on_screen() && !shown.hidden && !shown.minimized);
        assert!(!suspended(&window));

        // Workspace 3 on A: the window is parked, off screen but not minimized, where it was.
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        harness.state.capture_refresh();
        let place = harness.state.window_place(&id).expect("still placed");
        assert!(place.hidden && !place.minimized && !place.on_screen());
        assert_eq!(place.area, shown.area, "parked where it was on A");
        // Its frame callbacks come from the capture, for its workspace's output.
        assert_eq!(harness.state.hidden_window_output(&window), Some(output));
        assert!(suspended(&window), "nothing captures it");
        app.sync(&mut harness);

        // A thumbnail of it (the picker's) captures it: it draws again, and is suspended once
        // the thumbnail is gone.
        let thumbnail = harness.state.capture.thumbnail_create(ThumbnailSpec {
            source: CaptureSource::Toplevel(id.clone()),
            max_size: (320, 180).into(),
            max_fps: 30,
            paint_cursor: false,
            shield: false,
        });
        assert!(harness.state.window_is_captured(&window));
        harness.state.capture_refresh();
        assert!(!suspended(&window), "resumed while captured");
        harness.state.capture.thumbnail_destroy(thumbnail);
        harness.state.capture_refresh();
        assert!(suspended(&window), "suspended once nothing captures it");

        // `suspend_hidden = false` resumes it at once.
        harness.state.workspaces.config.suspend_hidden = false;
        harness.state.capture_refresh();
        assert!(!suspended(&window));
        harness.state.workspaces.config.suspend_hidden = true;
        harness.state.capture_refresh();
        assert!(suspended(&window));

        // Shown again: resumed, and no longer Skarn's to resume.
        run(&mut harness, r#"{"focus-workspace": "previous"}"#);
        harness.state.capture_refresh();
        assert!(!suspended(&window));
        assert!(harness.state.workspaces.suspended.is_empty());
        let back = harness.state.window_place(&id).expect("placed");
        assert!(back.on_screen() && back.area == shown.area);

        // Minimized: suspended by the minimize, which the refresh leaves alone, and it gets no
        // callbacks from the capture, on its hidden workspace or not.
        harness.state.minimize_window(&window);
        harness.state.capture_refresh();
        let place = harness.state.window_place(&id).expect("placed");
        assert!(place.minimized && !place.hidden && !place.on_screen());
        assert_eq!(harness.state.hidden_window_output(&window), None);
        assert!(suspended(&window));
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        harness.state.capture_refresh();
        assert!(
            harness.state.workspaces.suspended.is_empty(),
            "a minimized window is not hidden"
        );
        assert_eq!(harness.state.hidden_window_output(&window), None);
        assert!(suspended(&window));
        app.sync(&mut harness);
    }

    /// The capture pass draws a window parked on a hidden workspace from its own buffer: its
    /// scene, where it is parked and at the scale of its workspace's output, shows what its
    /// client drew, with nothing of the screen around it.
    #[test]
    #[ignore = "needs a Vulkan device: cargo test -- --ignored"]
    fn the_scene_of_a_parked_window_renders_its_buffer() {
        use smithay::backend::{
            allocator::Fourcc,
            renderer::{ExportMem, Texture},
        };

        use crate::{
            capture::{scene, views::SceneView},
            color::OutputColorState,
            render::VulkanRenderer,
        };

        // With `SKARN_VK_VALIDATION=1` the validation layer's messages are printed (`--nocapture`).
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let mut renderer = VulkanRenderer::new_for_any_device().expect("a Vulkan device");
        renderer.set_output_color(OutputColorState::SDR);
        harness.add_output("A", (1920, 1080), (0, 0));
        let mut app = harness.connect();
        // Opaque red: B, G, R, A in memory.
        let red = [0, 0, 255, 255];
        let toplevel = app.window_filled(&mut harness, 64, 48, red);
        let client_id = wayland_client::Proxy::id(&toplevel.surface).protocol_id();
        let window = harness
            .state
            .managed_windows()
            .find(|window| {
                window
                    .wl_surface()
                    .is_some_and(|surface| surface.id().protocol_id() == client_id)
            })
            .cloned()
            .expect("the window is managed");
        harness.state.capture_refresh();
        let id = identifier(&harness.state, &window);
        run(&mut harness, r#"{"focus-workspace": 3}"#);
        harness.state.capture_refresh();

        let place = harness.state.window_place(&id).expect("placed");
        assert!(place.hidden && !place.on_screen());
        let geometry = harness
            .state
            .capture_geometry(&CaptureSource::Toplevel(id.clone()))
            .expect("a geometry");
        assert_eq!(geometry.size, (64, 48).into());
        let built = scene::window_scene(&mut renderer, &place.window, place.area, &[], &geometry, None);
        let mut view = SceneView::new(&mut renderer, geometry.size, geometry.content_scale()).expect("a view");
        let drawn = view
            .update(&mut renderer, &built.elements(false), built.clear())
            .expect("drawn")
            .expect("something was drawn");
        drawn.wait().expect("the GPU is done");
        let texture = view.texture().texture();
        let mapping = renderer
            .copy_texture(texture, Rectangle::from_size(texture.size()), Fourcc::Argb8888)
            .expect("a readback");
        let pixels = renderer.map_texture(&mapping).expect("mapped").to_vec();
        let at = |x: usize, y: usize| -> [u8; 4] { pixels[(y * 64 + x) * 4..][..4].try_into().unwrap() };
        for (x, y) in [(0, 0), (32, 24), (63, 47)] {
            assert_eq!(at(x, y), red, "({x}, {y})");
        }
        app.sync(&mut harness);
    }
}
