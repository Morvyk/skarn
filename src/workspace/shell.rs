//! The compositor side of the workspaces (01 §3.5–§3.17): the model is told about outputs and
//! windows, and what its operations return is applied to the space, the keyboard focus and the
//! outputs' fullscreen caches.
//!
//! [`Skarn::apply_workspace_changes`] is the only place that maps and unmaps the windows of a
//! workspace that is shown or hidden. A `Hide` records each window's offset from its output's
//! origin in the model and unmaps it; a `Show` maps the parked windows back, bottom to top, re-based
//! on the output the workspace is shown on and clamped so that their frames' top-left corners stay
//! in its work area; maximized and fullscreen windows are fitted to that output again. The batch
//! ends with the keyboard focus: a `Focus` for the focused output gives the keyboard to that
//! workspace (its last focused window, else its topmost one), and a focus left on a window that
//! is not on screen any more is taken back the same way.
//!
//! The focused output (01 W10) is the most recent of: the pointer crossed onto it (with
//! `[workspaces] focus_follows_pointer`), the keyboard focus moved to something on it, a click on
//! its background, an action showed a workspace on it or `focus-output` named it.
//!
//! Windows of a transient family (a dialog and the window it belongs to) share one workspace:
//! a new transient joins its parent's, and moving any of them moves them all
//! ([`family_of`]).

use smithay::{
    desktop::{PopupManager, Window},
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, SERIAL_COUNTER},
    wayland::seat::WaylandFocus,
};
use tracing::debug;

use super::model::{Change, WorkspaceError, WorkspaceId};
use super::reference::WorkspaceTarget;
use crate::{
    decor::with_decoration,
    hooks::WindowChange,
    shell::{end_grab_for_hidden_window, shift_saved_geometry, Interactive},
    state::{KeyboardFocusTarget, Skarn},
    window as win,
};

/// Who asked for a window to be activated ([`Skarn::activate_window`]); only logged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationSource {
    /// xdg-activation.
    Protocol,
    /// wlr-foreign-toplevel-management's `activate`.
    Ftm,
    /// The IPC (`focus-window`, `restore-window`).
    Ipc,
    /// A key binding (`cycle-window`, `restore-window`).
    Bind,
    /// The screencast picker.
    Picker,
    /// The pointer moved onto the window (`[input] focus_follows_mouse`).
    Pointer,
}

/// Where a frame at `frame` goes to be shown in `work_area` (global logical coordinates): its
/// top-left corner is kept inside the work area, and on an axis where it is larger than the work
/// area it is pinned to the area's start, where its titlebar can be reached. A frame whose corner
/// is inside already does not move, so a window left straddling two outputs stays where it was.
pub fn clamp_to_work_area(frame: Rectangle<i32, Logical>, work_area: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    let axis = |position: i32, length: i32, area: i32, area_length: i32| {
        if length >= area_length {
            area
        } else {
            position.clamp(area, area + area_length.max(1) - 1)
        }
    };
    Point::from((
        axis(frame.loc.x, frame.size.w, work_area.loc.x, work_area.size.w),
        axis(frame.loc.y, frame.size.h, work_area.loc.y, work_area.size.h),
    ))
}

/// The transient family of `window` among `windows`: its root ancestor (following `parent_of`
/// while the parent is one of `windows`) and every descendant of that root, in the order of
/// `windows`. A chain of parents that loops ends where it would repeat itself. `window` itself is
/// always part of it.
pub fn family_of<W: PartialEq + Clone>(windows: &[W], window: &W, parent_of: impl Fn(&W) -> Option<W>) -> Vec<W> {
    let mut root = window.clone();
    let mut chain = vec![window.clone()];
    while let Some(parent) = parent_of(&root).filter(|parent| windows.contains(parent) && !chain.contains(parent)) {
        chain.push(parent.clone());
        root = parent;
    }
    let mut family = vec![root];
    loop {
        let before = family.len();
        for candidate in windows {
            if !family.contains(candidate) && parent_of(candidate).is_some_and(|parent| family.contains(&parent)) {
                family.push(candidate.clone());
            }
        }
        if family.len() == before {
            break;
        }
    }
    if !family.contains(window) {
        family.push(window.clone());
    }
    let mut ordered: Vec<W> = windows.iter().filter(|w| family.contains(w)).cloned().collect();
    for member in family {
        if !ordered.contains(&member) {
            ordered.push(member);
        }
    }
    ordered
}

impl Skarn {
    /// The output of the space called `name`.
    pub(crate) fn output_named(&self, name: &str) -> Option<Output> {
        self.space.outputs().find(|output| output.name() == name).cloned()
    }

    /// The origin of workspace `id`'s output in the layout: what its parked offsets are relative
    /// to. `None` while it is on no output.
    fn workspace_origin(&self, id: WorkspaceId) -> Option<Point<i32, Logical>> {
        let set = &self.workspaces.set;
        let output = set.get(id)?.output.as_deref()?;
        set.output_area(output).map(|area| area.loc)
    }

    /// The origin of the output of `window`'s workspace (see [`Skarn::workspace_origin`]).
    pub(crate) fn window_workspace_origin(&self, window: &Window) -> Option<Point<i32, Logical>> {
        self.workspace_origin(self.workspaces.set.workspace_of(window)?)
    }

    /// The output `window`'s workspace is on: where it is placed, maximized or made fullscreen
    /// while it is not in the space.
    pub(crate) fn window_workspace_output(&self, window: &Window) -> Option<Output> {
        self.workspace_output(self.workspaces.set.workspace_of(window)?)
    }

    /// Whether `window` is a member of a workspace that is not shown, or minimized: it is not in
    /// the space and its position is kept in the model.
    pub(crate) fn is_parked(&self, window: &Window) -> bool {
        self.workspaces
            .set
            .member(window)
            .is_some_and(|member| member.parked.is_some())
    }

    /// The guard of [`Skarn::map_window`] (01 §3.7): a parked window that is put somewhere (a client
    /// placing itself, an X11 configure, a new window centred on a hidden workspace) keeps that
    /// place as its parked offset and stays out of the space. Returns whether it was parked.
    pub(crate) fn park_moved_window(&mut self, window: &Window, location: Point<i32, Logical>) -> bool {
        let set = &self.workspaces.set;
        let Some(id) = set.workspace_of(window) else {
            return false;
        };
        if !self.is_parked(window) {
            return false;
        }
        let origin = self.workspace_origin(id).unwrap_or_default();
        self.workspaces.set.park(id, window, location - origin);
        true
    }

    /// Takes a changed `[workspaces]` table: rules update names, homes and persistence, and the
    /// persistent workspaces that do not exist are created. Called before the outputs are laid
    /// out by the config's apply pass and when an output appears, so that the first output
    /// already knows the rules.
    pub(crate) fn sync_workspaces_config(&mut self) {
        if self.workspaces.config == self.config.workspaces {
            return;
        }
        let config = self.config.workspaces.clone();
        let changes = self.workspaces.set.apply_config(config.behaviour(), config.rules());
        self.workspaces.config = config;
        self.apply_workspace_changes(changes);
    }

    /// `output` is up (the `on_output_added` hook): the workspaces that belong on it come back
    /// and it shows one of them (01 §3.9).
    pub(crate) fn workspace_output_added(&mut self, output: &Output) {
        self.sync_workspaces_config();
        let Some(area) = self.space.output_geometry(output) else {
            return;
        };
        let changes = self.workspaces.set.output_added(&output.name(), area);
        self.apply_workspace_changes(changes);
    }

    /// `output` is going away (the `on_output_removed` hook, while it is still in the space): what
    /// it showed is hidden, and its workspaces go to the focused output (01 §3.9).
    pub(crate) fn workspace_output_removed(&mut self, output: &Output) {
        let name = output.name();
        let changes = self.workspaces.set.output_removed(&name);
        self.apply_workspace_changes(changes);
        self.workspaces.set.forget_output(&name);
        if self.workspaces.pointer_output.as_ref() == Some(output) {
            self.workspaces.pointer_output = None;
        }
        if self.workspaces.set.outputs().is_empty() {
            self.on_focused_output_changed(None);
        }
    }

    /// The outputs were laid out again (the config's apply pass): what an output that moved shows
    /// moves with it (01 W15), and the model learns the outputs' new sizes.
    pub(crate) fn workspace_outputs_moved(&mut self) {
        let areas: Vec<(String, Rectangle<i32, Logical>)> = self
            .space
            .outputs()
            .filter_map(|output| Some((output.name(), self.space.output_geometry(output)?)))
            .collect();
        let mut changes = Vec::new();
        for (name, area) in areas {
            changes.extend(self.workspaces.set.output_moved(&name, area));
        }
        self.apply_workspace_changes(changes);
    }

    /// Joins a new managed window to its workspace (01 §3.6), once: its transient parent's (the
    /// window a dialog belongs to, the X11 window its `WM_TRANSIENT_FOR` names), else the special
    /// workspace the focused output shows, else its active one. On a hidden workspace the window
    /// is parked (its placement then happens relative to that workspace's output) and marks the
    /// workspace urgent. Called by `new_toplevel` and `map_window_request` before they place the
    /// window.
    pub(crate) fn assign_workspace(&mut self, window: &Window) -> WorkspaceId {
        if let Some(id) = self.workspaces.set.workspace_of(window) {
            return id;
        }
        let parent = self
            .window_parent(window)
            .and_then(|parent| self.workspaces.set.workspace_of(&parent));
        let id = match parent {
            Some(id) => id,
            None => {
                let (id, changes) = self.workspaces.set.target_for_new_window();
                self.apply_workspace_changes(changes);
                id
            }
        };
        let visible = self.workspaces.set.is_visible(id);
        let parked = (!visible).then(Point::default);
        self.workspaces.set.add_window(window.clone(), id, parked);
        self.workspaces.dirty = true;
        if !visible {
            debug!(workspace = ?id, "a new window opens on a hidden workspace");
            if win::set_urgent(window, true) {
                self.on_window_changed(window, WindowChange::URGENT);
            }
        }
        id
    }

    /// The transient parent of `window` among the managed windows: its xdg or portal parent, or
    /// the managed X11 window its `WM_TRANSIENT_FOR` names.
    fn window_parent(&self, window: &Window) -> Option<Window> {
        win::transient_parent_window(window).or_else(|| {
            let xid = win::x11_transient_for(window)?;
            self.managed_windows()
                .find(|other| {
                    *other != window && win::x11_window_id(other) == Some(xid) && !win::is_override_redirect(other)
                })
                .cloned()
        })
    }

    /// The transient family of `window` among the managed windows ([`family_of`]).
    pub(crate) fn window_family(&self, window: &Window) -> Vec<Window> {
        let windows: Vec<Window> = self
            .managed_windows()
            .filter(|window| !win::is_override_redirect(window))
            .cloned()
            .collect();
        family_of(&windows, window, |window| self.window_parent(window))
    }

    /// A window is gone for good (the `on_window_closed` hook): it leaves its workspace, which
    /// [`Skarn::workspace_refresh`] destroys if nothing keeps it.
    pub(crate) fn workspace_window_closed(&mut self, window: &Window) {
        if self.workspaces.set.remove_window(window).is_some() {
            self.workspaces.dirty = true;
        }
    }

    /// Once per main-loop turn, after the space dropped dead windows: members that died without
    /// being closed are dropped, the workspaces that are hidden, empty and not persistent are
    /// destroyed (01 W6), and the listeners hear of changed memberships. Nothing when no window
    /// joined or left a workspace.
    pub(crate) fn workspace_refresh(&mut self) {
        if !std::mem::take(&mut self.workspaces.dirty) {
            return;
        }
        let dead: Vec<Window> = self
            .workspaces
            .set
            .iter()
            .flat_map(|ws| &ws.members)
            .filter(|member| !member.window.alive())
            .map(|member| member.window.clone())
            .collect();
        for window in &dead {
            self.workspaces.set.remove_window(window);
        }
        let changes = self.workspaces.set.gc();
        if changes.is_empty() {
            self.on_workspaces_changed();
        } else {
            self.apply_workspace_changes(changes);
        }
    }

    /// The keyboard focus moved (the `on_focus_changed` hook): a window is its workspace's last
    /// focus, and the output of what has the keyboard is the focused output.
    pub(crate) fn workspace_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        let output = match focus {
            Some(KeyboardFocusTarget::Window(window)) => self.workspace_focus_window(window),
            Some(KeyboardFocusTarget::Popup(popup)) => match self.window_for_surface_tree(popup.wl_surface()) {
                Some(window) => self.workspace_focus_window(&window),
                None => self
                    .layer_for_surface(popup.wl_surface())
                    .map(|(output, _)| output.name()),
            },
            Some(KeyboardFocusTarget::Layer(layer)) => self
                .layer_for_surface(layer.wl_surface())
                .map(|(output, _)| output.name()),
            Some(KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_)) | None => None,
        };
        if let Some(output) = output {
            let changes = self.workspaces.set.keyboard_on(&output);
            self.apply_workspace_changes(changes);
        }
    }

    /// Records `window` as its workspace's last focus; the output that workspace is on.
    fn workspace_focus_window(&mut self, window: &Window) -> Option<String> {
        let set = &mut self.workspaces.set;
        set.set_last_focus(window);
        let id = set.workspace_of(window)?;
        set.get(id)?.output.clone()
    }

    /// The pointer moved: when it crossed onto another output, that output becomes the focused
    /// output (with `[workspaces] focus_follows_pointer`). One comparison per motion otherwise.
    pub(crate) fn workspace_pointer_moved(&mut self) {
        let location = self.pointer.current_location();
        let under = self.space.output_under(location).next().cloned();
        if under == self.workspaces.pointer_output {
            return;
        }
        self.workspaces.pointer_output = under.clone();
        if let Some(output) = under {
            let changes = self.workspaces.set.pointer_on(&output.name());
            self.apply_workspace_changes(changes);
        }
    }

    /// A click on the empty background at `location`: its output becomes the focused output.
    pub(crate) fn workspace_background_clicked(&mut self, location: Point<f64, Logical>) {
        let output = self.space.output_under(location).next().cloned();
        if let Some(output) = output {
            let changes = self.workspaces.set.keyboard_on(&output.name());
            self.apply_workspace_changes(changes);
        }
    }

    /// Applies what a model operation returned, in order (01 §3.7): the only place that maps and
    /// unmaps the windows of workspaces shown and hidden. Then the keyboard focus (a `Focus` for
    /// the focused output, or a focus left on a window that went), the pointer focus (a synthetic
    /// motion, so what is under a pointer that did not move is entered), the outputs' fullscreen
    /// caches and the listeners ([`Skarn::on_workspaces_changed`],
    /// [`Skarn::on_focused_output_changed`]).
    pub(crate) fn apply_workspace_changes(&mut self, changes: Vec<Change<Window>>) {
        if changes.is_empty() {
            return;
        }
        let mut touched: Vec<String> = Vec::new();
        let mut hidden: Vec<Window> = Vec::new();
        let mut focus: Option<WorkspaceId> = None;
        let mut focused_output: Option<String> = None;
        let mut moved_windows = false;
        for change in changes {
            match change {
                Change::Hide { workspace, output } => {
                    hidden.extend(self.hide_workspace(workspace, &output));
                    touched.push(output);
                    moved_windows = true;
                }
                Change::Show { workspace, output } => {
                    self.show_workspace(workspace, &output);
                    touched.push(output);
                    moved_windows = true;
                }
                Change::Translate { workspace, delta } => {
                    self.translate_workspace(workspace, delta);
                    moved_windows = true;
                }
                Change::Moved { window, to, .. } => {
                    match self.apply_moved(&window, to) {
                        Some(output) => touched.push(output),
                        None => hidden.push(window),
                    }
                    moved_windows = true;
                }
                Change::Focus { workspace } => focus = Some(workspace),
                Change::FocusOutput { output } => focused_output = Some(output),
                Change::Created(_) | Change::Destroyed(_) | Change::Updated(_) => {}
            }
        }
        touched.sort();
        touched.dedup();
        for output in &touched {
            self.refresh_fullscreen_cache(output);
        }
        if !hidden.is_empty() {
            self.end_grabs_of_hidden_windows(&hidden);
            // A workspace that was hidden may be empty now: destroyed in the next refresh.
            self.workspaces.dirty = true;
        }
        self.settle_workspace_focus(focus);
        if moved_windows {
            self.refresh_pointer_focus();
            self.schedule_repaint_all();
        }
        if let Some(name) = focused_output {
            let output = self.output_named(&name);
            self.on_focused_output_changed(output.as_ref());
        }
        self.on_workspaces_changed();
    }

    /// The keyboard focus after a batch: `focus` if it came for the focused output, else, if the
    /// focus is on a window that is not in the space any more (or a menu of one), what the focused
    /// output shows.
    ///
    /// A batch can come from a focus change Smithay is reporting (the keyboard went to something
    /// on another output: `workspace_focus_changed`), with the keyboard's lock held: the focus is
    /// then read without asking the keyboard, and moved only once the report is over.
    fn settle_workspace_focus(&mut self, focus: Option<WorkspaceId>) {
        let focused_output = self.workspaces.set.focused_output().map(str::to_owned);
        let target = focus
            .filter(|id| focused_output.is_some() && self.workspaces.set.shown_on(*id) == focused_output.as_deref());
        if let Some(id) = target {
            if !self.defer_while_keyboard_busy(move |state| state.settle_workspace_focus(focus)) {
                self.focus_workspace(id);
            }
            return;
        }
        let Some(window) = self.focused_window() else {
            return;
        };
        if self.space.elements().any(|shown| *shown == window) {
            return;
        }
        if self.defer_while_keyboard_busy(move |state| state.settle_workspace_focus(focus)) {
            return;
        }
        let shown = focused_output
            .as_deref()
            .and_then(|output| self.workspaces.set.slot(output))
            .map(|slot| slot.special.unwrap_or(slot.active));
        match shown {
            Some(id) => self.focus_workspace(id),
            None => self.refocus_topmost(SERIAL_COUNTER.next_serial()),
        }
    }

    /// `Hide`: the members of `id` in the space leave it, bottom to top, each parked at its
    /// offset from `output`'s origin (the model keeps the area of an output being removed until
    /// its hides were applied). Returns them.
    fn hide_workspace(&mut self, id: WorkspaceId, output: &str) -> Vec<Window> {
        let origin = self
            .workspaces
            .set
            .output_area(output)
            .map(|area| area.loc)
            .unwrap_or_default();
        let members: Vec<Window> = match self.workspaces.set.get(id) {
            Some(ws) => ws
                .members
                .iter()
                .filter(|member| member.parked.is_none())
                .map(|member| member.window.clone())
                .collect(),
            None => return Vec::new(),
        };
        let stacked: Vec<Window> = self
            .space
            .elements()
            .filter(|window| members.contains(window))
            .cloned()
            .collect();
        for window in &stacked {
            let location = self.space.element_location(window).unwrap_or_default();
            self.workspaces.set.park(id, window, location - origin);
            shift_saved_geometry(window, Point::default() - origin);
            let deactivated = window.set_activated(false);
            win::send_configure(window, false);
            self.space.unmap_elem(window);
            self.forget_decoration_hover(window);
            let change = if deactivated {
                WindowChange::WORKSPACE | WindowChange::STATE
            } else {
                WindowChange::WORKSPACE
            };
            self.on_window_changed(window, change);
        }
        // Members the space did not hold (a window that has not mapped yet) are parked where they
        // would have been, so that the model's invariants hold.
        for window in members.iter().filter(|window| !stacked.contains(window)) {
            self.workspaces.set.park(id, window, Point::default());
        }
        stacked
    }

    /// The hover and press state of `window`'s decoration, which leaves the screen.
    fn forget_decoration_hover(&mut self, window: &Window) {
        with_decoration(window, |deco| {
            deco.hover = None;
            deco.pressed = None;
        });
        if self
            .decoration_hover
            .as_ref()
            .is_some_and(|(hovered, _)| hovered == window)
        {
            self.decoration_hover = None;
            self.decoration_cursor = None;
            self.refresh_cursor_status();
        }
    }

    /// `Show`: the parked members of `id` that are not minimized are mapped on `output`, bottom to
    /// top, and fitted to it; a special workspace shown over it stays on top.
    fn show_workspace(&mut self, id: WorkspaceId, output: &str) {
        let Some((origin, work_area)) = self.output_placement(output) else {
            return;
        };
        let shown = self.workspaces.set.unpark(id);
        for (window, offset) in &shown {
            self.map_parked(window, origin, work_area, *offset);
        }
        for (window, _) in &shown {
            self.fit_shown_window(window);
            crate::shell::take_awaiting_focus(window);
        }
        self.raise_special_on(output, id);
    }

    /// The origin and work area of output `name` (the model's area while its output is going).
    fn output_placement(&self, name: &str) -> Option<(Point<i32, Logical>, Rectangle<i32, Logical>)> {
        let area = self.workspaces.set.output_area(name)?;
        let work_area = self
            .output_named(name)
            .and_then(|output| self.work_area(&output))
            .unwrap_or(area);
        Some((area.loc, work_area))
    }

    /// Maps the parked `window` at `offset` from `origin`, its frame kept in `work_area`.
    pub(crate) fn map_parked(
        &mut self,
        window: &Window,
        origin: Point<i32, Logical>,
        work_area: Rectangle<i32, Logical>,
        offset: Point<i32, Logical>,
    ) {
        shift_saved_geometry(window, origin);
        let (frame_size, client) = self.frame_size_and_offset(window);
        let frame = Rectangle::new(origin + offset - client, frame_size);
        let location = clamp_to_work_area(frame, work_area) + client;
        self.map_window(window, location, false);
        self.on_window_changed(window, WindowChange::WORKSPACE);
    }

    /// A window that came back on screen, maybe on another output: a maximized or fullscreen one
    /// takes that output's size, and an X11 one is told where it is and raised on the X side.
    fn fit_shown_window(&mut self, window: &Window) {
        if win::is_fullscreen(window) {
            self.refit_fullscreen(window);
        } else if win::is_maximized(window) {
            self.remaximize(window);
        }
        if window.x11_surface().is_some() {
            self.configure_x11_from_space(window);
            self.raise_x11_window(window);
        }
    }

    /// `Translate`: the members of `id` in the space move by `delta` with their output.
    fn translate_workspace(&mut self, id: WorkspaceId, delta: Point<i32, Logical>) {
        let Some(ws) = self.workspaces.set.get(id) else {
            return;
        };
        let members: Vec<Window> = ws
            .members
            .iter()
            .filter(|member| member.parked.is_none())
            .map(|member| member.window.clone())
            .collect();
        let stacked: Vec<(Window, Point<i32, Logical>)> = self
            .space
            .elements()
            .filter(|window| members.contains(window))
            .filter_map(|window| Some((window.clone(), self.space.element_location(window)?)))
            .collect();
        for (window, location) in stacked {
            shift_saved_geometry(&window, delta);
            self.map_window(&window, location + delta, false);
            self.configure_x11_from_space(&window);
        }
    }

    /// `Moved`: `window` joined `to`. Hidden there, it leaves the space; shown, it is mapped on
    /// top of `to`'s windows from its parked offset (unless the `Show` of `to` mapped it already).
    /// The output it is shown on, or `None` when it is hidden.
    fn apply_moved(&mut self, window: &Window, to: WorkspaceId) -> Option<String> {
        let Some(output) = self.workspaces.set.shown_on(to).map(str::to_owned) else {
            if self.space.elements().any(|shown| shown == window) {
                let deactivated = window.set_activated(false);
                win::send_configure(window, false);
                self.space.unmap_elem(window);
                self.forget_decoration_hover(window);
                if deactivated {
                    self.on_window_changed(window, WindowChange::STATE);
                }
            }
            self.on_window_changed(window, WindowChange::WORKSPACE);
            return None;
        };
        if let Some(offset) = self.workspaces.set.unpark_window(window) {
            if let Some((origin, work_area)) = self.output_placement(&output) {
                self.map_parked(window, origin, work_area, offset);
                self.fit_shown_window(window);
                self.raise_special_on(&output, to);
            }
        }
        self.on_window_changed(window, WindowChange::WORKSPACE);
        Some(output)
    }

    /// Raises the special workspace `output` shows back over its regular windows (01 W16), after
    /// something of the regular workspace `id` came up. Nothing when `id` is that special one.
    fn raise_special_on(&mut self, output: &str, id: WorkspaceId) {
        let set = &self.workspaces.set;
        let Some(special) = set
            .slot(output)
            .and_then(|slot| slot.special)
            .filter(|special| *special != id)
        else {
            return;
        };
        let Some(ws) = set.get(special) else {
            return;
        };
        let members: Vec<&Window> = ws.members.iter().map(|member| &member.window).collect();
        let stacked: Vec<Window> = self
            .space
            .elements()
            .filter(|window| members.contains(window))
            .cloned()
            .collect();
        for window in &stacked {
            self.space.raise_element(window, false);
        }
    }

    /// After `window` was focused or raised: a special workspace shown over its workspace's
    /// output stays above it.
    pub(crate) fn raise_special_over(&mut self, window: &Window) {
        let set = &self.workspaces.set;
        let Some(id) = set.workspace_of(window) else {
            return;
        };
        if let Some(output) = set.shown_on(id).map(str::to_owned) {
            self.raise_special_on(&output, id);
        }
    }

    /// Sets the fullscreen cache of output `name` (read by the renderer, VRR and hit testing)
    /// from the model (01 W11): the fullscreen window of the workspace it shows on top (the
    /// special one when one is shown, whose lack of one leaves the output composited normally).
    fn refresh_fullscreen_cache(&mut self, name: &str) {
        let Some(output) = self.output_named(name) else {
            return;
        };
        let set = &self.workspaces.set;
        let window = set
            .slot(name)
            .map(|slot| slot.special.unwrap_or(slot.active))
            .and_then(|id| set.get(id))
            .and_then(|ws| ws.fullscreen.clone())
            .filter(|window| win::is_fullscreen(window) && self.space.elements().any(|shown| shown == window));
        if crate::shell::set_fullscreen_cache(&output, window) {
            // The swapchain buffers are stale after direct scanout: force a full redraw.
            self.backend.reset_buffers(&output);
        }
    }

    /// Whether `window` belongs to what `output` shows on top (its special workspace when one is
    /// shown, else its active one), or to no workspace at all: only then may it be the output's
    /// fullscreen window.
    pub(crate) fn shows_on_top(&self, output: &Output, window: &Window) -> bool {
        let set = &self.workspaces.set;
        let Some(id) = set.workspace_of(window) else {
            return true;
        };
        set.slot(&output.name())
            .is_some_and(|slot| slot.special.unwrap_or(slot.active) == id)
    }

    /// Ends what a window that left the screen took part in: an interactive move or resize of
    /// it, a pointer grab a press on it holds, and its menus (01 §3.7 `Hide` steps 3 and 4).
    fn end_grabs_of_hidden_windows(&mut self, hidden: &[Window]) {
        let interactive = match &self.interactive {
            Some(Interactive::Move(window)) | Some(Interactive::Resize(window)) => hidden.contains(window),
            None => false,
        };
        let pointer = self.pointer.clone();
        let pressed_on_hidden = pointer.is_grabbed()
            && pointer
                .grab_start_data()
                .and_then(|start| start.focus.map(|(surface, _)| surface))
                .and_then(|surface| self.window_for_surface_tree(&surface))
                .is_some_and(|window| hidden.contains(&window));
        if interactive || pressed_on_hidden {
            let (modal, time) = (self.ui.is_modal(), self.clock.now().as_millis());
            end_grab_for_hidden_window(self, &pointer, modal, SERIAL_COUNTER.next_serial(), time);
            if interactive {
                self.interactive = None;
            }
        }
        for window in hidden {
            let Some(surface) = window.wl_surface().map(|surface| surface.into_owned()) else {
                continue;
            };
            let popups: Vec<_> = PopupManager::popups_for_surface(&surface)
                .map(|(popup, _)| popup)
                .collect();
            for popup in popups {
                // Children of a popup dismissed before are dismissed already.
                let _ = PopupManager::dismiss_popup(&surface, &popup);
            }
        }
    }

    /// Gives the keyboard to workspace `id` (01 W9, §3.10): an exclusive layer surface keeps it;
    /// else the workspace's last focused window if it is on screen, else its topmost one, else
    /// nothing has it and the output's windows are drawn inactive.
    pub(crate) fn focus_workspace(&mut self, id: WorkspaceId) {
        // The lock (S1.WM.13) keeps the keyboard; it records where the focus goes at unlock.
        if self.is_locked() {
            return;
        }
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(layer) = self.exclusive_layer() {
            self.focus_layer(&layer, serial);
            return;
        }
        let Some(ws) = self.workspaces.set.get(id) else {
            return;
        };
        let focusable =
            |window: &Window| !win::is_override_redirect(window) && self.space.elements().any(|shown| shown == window);
        let members: Vec<&Window> = ws.members.iter().map(|member| &member.window).collect();
        let candidate = ws.last_focus.clone().filter(|window| focusable(window)).or_else(|| {
            self.space
                .elements()
                .rev()
                .find(|window| members.contains(window) && !win::is_override_redirect(window))
                .cloned()
        });
        if let Some(window) = candidate {
            self.focus_window(&window, serial);
            return;
        }
        let output = self
            .workspaces
            .set
            .shown_on(id)
            .and_then(|name| self.output_named(name));
        let deactivated: Vec<Window> = self
            .space
            .elements()
            .filter(|window| {
                output
                    .as_ref()
                    .is_some_and(|output| self.space.outputs_for_element(window).contains(output))
            })
            .filter(|window| window.set_activated(false))
            .cloned()
            .collect();
        for window in &deactivated {
            win::send_configure(window, false);
            self.on_window_changed(window, WindowChange::STATE);
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            let had_focus = keyboard.current_focus().is_some();
            keyboard.set_focus(self, None, serial);
            // Smithay does not report a cleared focus through `SeatHandler::focus_changed`.
            if had_focus {
                self.on_focus_changed(None);
            }
        }
        self.schedule_repaint_all();
    }

    /// Activates `window` (01 W13, contract A6), for xdg-activation, wlr-foreign-toplevel
    /// `activate`, the IPC's focus and restore and the picker: a minimized window is restored; if
    /// its workspace is shown on some output, that becomes the focused output and nothing moves;
    /// a hidden workspace is shown on the focused output. Then the window is focused and raised
    /// with its family, and asks for attention no more. While the session is locked only its
    /// urgency is cleared.
    pub fn activate_window(&mut self, window: &Window, source: ActivationSource) {
        self.activate(window, source, true);
    }

    /// [`Skarn::activate_window`] without raising: the window gets the keyboard focus and is the
    /// active window, but its family stays where it is in the stack (the IPC's `raise = false`,
    /// focus follows mouse).
    pub fn activate_window_no_raise(&mut self, window: &Window, source: ActivationSource) {
        self.activate(window, source, false);
    }

    fn activate(&mut self, window: &Window, source: ActivationSource, raise: bool) {
        if win::is_override_redirect(window) || !window.alive() {
            return;
        }
        debug!(?source, raise, title = win::title(window), "window activated");
        // While the session is locked it is where the keyboard goes at unlock (S1.WM.13).
        if !self.lock_keeps_keyboard(Some(KeyboardFocusTarget::Window(window.clone()))) {
            if self.is_minimized(window) {
                // Restoring shows its workspace and focuses it.
                self.restore_window(window);
            } else {
                self.show_workspace_of(window);
                if raise {
                    self.focus_window(window, SERIAL_COUNTER.next_serial());
                } else {
                    self.focus_window_no_raise(window);
                }
            }
        }
        if win::set_urgent(window, false) {
            self.on_window_changed(window, WindowChange::URGENT);
        }
    }

    /// Gives `window` (or the modal dialog that has the keyboard in its stead) the keyboard and
    /// makes it the active window, without touching the stack.
    fn focus_window_no_raise(&mut self, window: &Window) {
        if !self.space.elements().any(|shown| shown == window) {
            return;
        }
        let target = self.modal_target(window);
        self.activate_only(&target);
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(
                self,
                Some(KeyboardFocusTarget::Window(target)),
                SERIAL_COUNTER.next_serial(),
            );
        }
        for element in self.space.elements() {
            win::send_configure(element, false);
        }
        self.schedule_repaint_all();
    }

    /// Makes `window`'s workspace shown: the focused output moves to the output showing it, or a
    /// hidden one is shown on the focused output (special ones over it). The caller focuses the
    /// window.
    pub(crate) fn show_workspace_of(&mut self, window: &Window) {
        let set = &mut self.workspaces.set;
        let Some(id) = set.workspace_of(window) else {
            return;
        };
        let changes = match set.shown_on(id).map(str::to_owned) {
            Some(output) => set.keyboard_on(&output),
            None => match set.focus(&WorkspaceTarget::Id(id)) {
                Ok(changes) => changes,
                Err(err) => {
                    debug!("cannot show the workspace of a window: {err}");
                    return;
                }
            },
        };
        // The window is focused by the caller, not the workspace's last focus.
        let changes = changes
            .into_iter()
            .filter(|change| !matches!(change, Change::Focus { .. }))
            .collect();
        self.apply_workspace_changes(changes);
    }

    /// `move-window-to-workspace` (01 §3.8 `move_family`): `window`'s transient family joins
    /// `target` (created if it does not exist); with `follow` the target is shown on the focused
    /// output as `focus-workspace` would and the window is focused. A fullscreen window that
    /// cannot stay fullscreen there (the target has one) is taken out of fullscreen.
    pub fn move_window_to_workspace(
        &mut self,
        window: &Window,
        target: &WorkspaceTarget,
        follow: bool,
    ) -> Result<(), WorkspaceError> {
        if self.workspaces.set.workspace_of(window).is_none() {
            return Err(WorkspaceError::NoSuchWindow);
        }
        let family = self.window_family(window);
        let mut entries = Vec::new();
        let mut mapped = Vec::new();
        for member in &family {
            let Some(id) = self.workspaces.set.workspace_of(member) else {
                continue;
            };
            let origin = self.workspace_origin(id).unwrap_or_default();
            let offset = match self.space.element_location(member) {
                Some(location) => {
                    mapped.push((member.clone(), origin));
                    location - origin
                }
                None => self
                    .workspaces
                    .set
                    .member(member)
                    .and_then(|member| member.parked)
                    .unwrap_or_default(),
            };
            entries.push((member.clone(), offset));
        }
        // The window the action names leads: the model takes the source workspace from it.
        if let Some(index) = entries.iter().position(|(member, _)| member == window) {
            let lead = entries.remove(index);
            entries.insert(0, lead);
        }
        let changes = self.workspaces.set.move_family(&entries, target, follow)?;
        // Members that were on screen are parked now, their saved geometries with them.
        for (member, origin) in &mapped {
            if self.is_parked(member) {
                shift_saved_geometry(member, Point::default() - *origin);
            }
        }
        self.apply_workspace_changes(changes);
        for member in &family {
            let keeps = self
                .workspaces
                .set
                .workspace_of(member)
                .and_then(|id| self.workspaces.set.get(id))
                .is_some_and(|ws| ws.fullscreen.as_ref() == Some(member));
            if win::is_fullscreen(member) && !keeps {
                self.unfullscreen_window(member);
            }
        }
        if follow && self.space.elements().any(|shown| shown == window) {
            self.focus_window(window, SERIAL_COUNTER.next_serial());
        }
        self.workspaces.dirty = true;
        Ok(())
    }

    /// The workspaces the focused output shows: its active one and the special one over it.
    pub(crate) fn focused_output_workspaces(&self) -> Vec<WorkspaceId> {
        let set = &self.workspaces.set;
        set.focused_output()
            .and_then(|output| set.slot(output))
            .map(|slot| [Some(slot.active), slot.special].into_iter().flatten().collect())
            .unwrap_or_default()
    }

    /// The topmost window of the space that is not an X11 menu, of workspace `id` (`None`: of
    /// any workspace).
    pub(crate) fn topmost_window_of(&self, id: Option<WorkspaceId>) -> Option<Window> {
        self.space
            .elements()
            .rev()
            .filter(|window| !win::is_override_redirect(window))
            .find(|window| id.is_none() || self.workspaces.set.workspace_of(window) == id)
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn at(x: i32, y: i32) -> Point<i32, Logical> {
        Point::from((x, y))
    }

    /// The work area of a 1920 x 1080 output right of another, with a 40 px bar at the bottom.
    fn area() -> Rectangle<i32, Logical> {
        rect(1920, 0, 1920, 1040)
    }

    #[test]
    fn a_frame_inside_the_work_area_stays_where_it_is() {
        assert_eq!(clamp_to_work_area(rect(2000, 100, 800, 600), area()), at(2000, 100));
        // Hanging over the far edges is fine: only the top-left corner is kept inside.
        assert_eq!(clamp_to_work_area(rect(3500, 900, 800, 600), area()), at(3500, 900));
    }

    #[test]
    fn a_frame_outside_the_work_area_is_brought_in_by_its_top_left_corner() {
        // Left of the output (it was on the other one) and above it.
        assert_eq!(clamp_to_work_area(rect(100, -50, 800, 600), area()), at(1920, 0));
        // Past the far edges: the corner goes to the last pixel of the work area.
        assert_eq!(clamp_to_work_area(rect(4000, 1200, 800, 600), area()), at(3839, 1039));
    }

    #[test]
    fn a_frame_larger_than_the_work_area_is_pinned_to_its_start() {
        assert_eq!(clamp_to_work_area(rect(2500, 300, 2000, 600), area()), at(1920, 300));
        assert_eq!(clamp_to_work_area(rect(2500, 300, 800, 1040), area()), at(2500, 0));
    }

    #[test]
    fn parked_offsets_re_base_on_another_output() {
        // A window at (2020, 130) on the right output is parked at (100, 130) from its origin and
        // comes back on the left output at the same place in it.
        let right = at(1920, 0);
        let offset = at(2020, 130) - right;
        assert_eq!(offset, at(100, 130));
        let left = rect(0, 0, 1920, 1040);
        assert_eq!(
            clamp_to_work_area(rect(offset.x, offset.y, 800, 600), left),
            at(100, 130)
        );
        // On a smaller output the corner is kept inside.
        let small = rect(0, 0, 1280, 720);
        let far = at(1500, 900);
        assert_eq!(clamp_to_work_area(rect(far.x, far.y, 800, 600), small), at(1279, 719));
    }

    /// Windows 1…6: 2 and 3 are dialogs of 1, 4 a dialog of 3, 5 alone, 6 a dialog of a window
    /// that is not managed.
    fn parent(window: &u32) -> Option<u32> {
        match window {
            2 | 3 => Some(1),
            4 => Some(3),
            6 => Some(9),
            _ => None,
        }
    }

    #[test]
    fn a_family_is_the_root_and_all_its_descendants() {
        let windows = [5, 4, 1, 2, 3, 6];
        for member in [1, 2, 3, 4] {
            assert_eq!(family_of(&windows, &member, parent), [4, 1, 2, 3], "from {member}");
        }
        assert_eq!(family_of(&windows, &5, parent), [5]);
        // A parent that is not among the windows holds nothing together.
        assert_eq!(family_of(&windows, &6, parent), [6]);
    }

    #[test]
    fn a_family_whose_parents_loop_ends_where_it_would_repeat() {
        let looped = |window: &u32| match window {
            1 => Some(2),
            2 => Some(1),
            3 => Some(2),
            _ => None,
        };
        assert_eq!(family_of(&[1, 2, 3, 4], &3, looped), [1, 2, 3]);
        // A window that is not among the windows is its own family.
        assert_eq!(family_of(&[1, 2], &7, |_| None), [7]);
    }
}
