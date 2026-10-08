//! `DeskView` (03 §5.2): what the panel's components know of the compositor — its windows,
//! workspaces and outputs, the focus and the lock — as one snapshot.
//!
//! The components draw from it instead of reaching into `Skarn`, which their layouts cannot do
//! (a [`ShellSource`](super::host::ShellSource) lays out through `&self`). The hooks that report a
//! change of any of it mark it dirty ([`Skarn::panel_desk_dirty`]); the next `panel_apply`
//! rebuilds it once, however many changes came, and the components compare what they show.
//!
//! It is gathered the way the IPC gathers its lists (`Skarn::{ipc_windows, ipc_workspaces,
//! ipc_outputs}`), so a window's identity, its icon descriptor and a workspace's id are the ones
//! `skarn msg` shows: one implementation, not two.

// The later components read all of it (CMP.3–CMP.14).
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::BTreeMap;

use skarn_ipc::model::{Power, Window, Workspace};

use crate::{
    decor::{with_decoration, IconSource},
    state::Skarn,
    ui::kit::Rect,
};

/// A window as the panel sees it: the IPC's description (id, app id, title, pid, icon, workspace,
/// output, state, geometry).
pub type TaskWindow = Window;

/// A workspace as the panel sees it: the IPC's description (id, number, name, label, output,
/// active, urgent, window count).
pub type WorkspaceView = Workspace;

/// What the panel needs of an output.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputFacts {
    pub name: String,
    /// Position and size in the global space (logical pixels).
    pub logical: Rect,
    pub scale: f64,
    /// Switched on (DPMS).
    pub lit: bool,
    /// Its shown workspace has a fullscreen window.
    pub fullscreen_shown: bool,
    /// Its bar is going to be flat (a maximized window is on it, `[panel] reactive_maximized`):
    /// the components that place things by the bar's card read its margin as 0.
    pub bar_flat: bool,
}

/// The compositor's facts for the panel (see the module documentation).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeskView {
    /// Counts the rebuilds that changed something.
    pub generation: u64,
    /// The managed windows, in the order they were listed (`created_seq`).
    pub windows: Vec<TaskWindow>,
    /// Every workspace, special ones included, as the IPC lists them.
    pub workspaces: Vec<WorkspaceView>,
    pub outputs: Vec<OutputFacts>,
    pub focused_output: Option<String>,
    /// The active window's id.
    pub active_window: Option<String>,
    pub locked: bool,
    /// Each window's icon as its titlebar draws it, by window id (the opened apps, 03 §6.4.1):
    /// the IPC's descriptor names the icon, but its own pixels (`xdg_toplevel_icon_v1`
    /// buffers, `_NET_WM_ICON`) are only here, and reading the descriptor's PNG would be file
    /// I/O on the main thread.
    pub icons: BTreeMap<String, IconSource>,
}

impl DeskView {
    /// Output `name`'s facts.
    pub fn output(&self, name: &str) -> Option<&OutputFacts> {
        self.outputs.iter().find(|output| output.name == name)
    }

    /// The same facts as `other`, whatever the generations say.
    pub fn same_as(&self, other: &DeskView) -> bool {
        DeskView {
            generation: other.generation,
            ..self.clone()
        } == *other
    }
}

impl Skarn {
    /// Something the [`DeskView`] reflects changed (a window, a workspace, an output, the focus,
    /// the lock): it is rebuilt once at the next `panel_apply`. Called from the hooks, some of
    /// them inside Smithay's keyboard lock, so it only marks and wakes the host.
    pub fn panel_desk_dirty(&mut self) {
        if !self.panel.enabled {
            return;
        }
        self.panel.ui.desk_dirty = true;
        self.panel.host.wake();
    }

    /// The compositor's facts now (≤ 0.3 ms for 50 windows, 03 §5.2: the IPC does as much per
    /// change).
    pub(crate) fn panel_desk_view(&self) -> DeskView {
        let mut windows = self.ipc_windows();
        windows.sort_by_key(|window| window.created_seq);
        let active_window = windows
            .iter()
            .find(|window| window.focused)
            .map(|window| window.id.clone());
        let listed = self.ipc_outputs();
        let focused_output = listed
            .iter()
            .find(|output| output.focused)
            .map(|output| output.name.clone());
        let outputs: Vec<OutputFacts> = listed
            .into_iter()
            .map(|output| {
                let fullscreen_shown = self
                    .space
                    .outputs()
                    .find(|candidate| candidate.name() == output.name)
                    .is_some_and(|candidate| crate::shell::fullscreen_window(candidate).is_some());
                OutputFacts {
                    logical: Rect::new(
                        (output.logical.x, output.logical.y).into(),
                        (output.logical.width, output.logical.height).into(),
                    ),
                    scale: output.scale,
                    lit: output.power != Power::Off,
                    fullscreen_shown,
                    bar_flat: self.panel.host.bar_flat_target(&output.name),
                    name: output.name,
                }
            })
            .collect();
        let icons = self
            .capture
            .toplevels()
            .map(|info| {
                let icon = with_decoration(info.window, |deco| deco.icon_source.clone());
                (info.identifier.to_string(), icon)
            })
            .collect();
        DeskView {
            generation: 0,
            windows,
            workspaces: self.ipc_workspaces(),
            outputs,
            focused_output,
            active_window,
            locked: self.is_locked(),
            icons,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::panel::fixtures;

    #[test]
    fn desk_view_from_fixture() {
        let desk = fixtures::desk();
        // 03 §5.4: six windows of four apps on three workspaces, one urgent, one minimised.
        assert_eq!(desk.windows.len(), 6);
        let apps: BTreeSet<&str> = desk.windows.iter().map(|window| window.app_id.as_str()).collect();
        assert_eq!(apps.len(), 4);
        let used: BTreeSet<&str> = desk
            .windows
            .iter()
            .filter_map(|window| window.workspace.as_deref())
            .collect();
        assert_eq!(used.len(), 3);
        assert_eq!(desk.windows.iter().filter(|window| window.urgent).count(), 1);
        assert_eq!(desk.windows.iter().filter(|window| window.minimized).count(), 1);
        // In listing order, the active one among them.
        assert!(desk
            .windows
            .windows(2)
            .all(|pair| pair[0].created_seq < pair[1].created_seq));
        let active = desk.active_window.as_deref().expect("an active window");
        assert!(desk.windows.iter().any(|window| window.id == active && window.focused));
        // 04 §2.5: pills 1 to 4 on the output, 2 active; the workspace counts agree with the
        // windows.
        let output = desk.output(fixtures::OUTPUT).expect("the fixture's output");
        assert_eq!((output.logical.size.w, output.logical.size.h), (1280, 720));
        let active: Vec<_> = desk
            .workspaces
            .iter()
            .filter(|workspace| workspace.active && !workspace.special)
            .map(|workspace| workspace.id.as_str())
            .collect();
        assert_eq!(active, ["2"]);
        for workspace in &desk.workspaces {
            let members = desk
                .windows
                .iter()
                .filter(|window| window.workspace.as_deref() == Some(workspace.id.as_str()))
                .count();
            assert_eq!(workspace.windows as usize, members, "workspace {}", workspace.id);
        }
        assert!(desk.same_as(&DeskView {
            generation: 9,
            ..desk.clone()
        }));
    }
}
