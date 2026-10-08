//! The workspace and output actions (01 §4.1, contract §1.4): `focus-workspace`,
//! `move-window-to-workspace`, `move-window-to-output`, `toggle-special-workspace`,
//! `rename-workspace`, `move-workspace-to-output` and `focus-output`, for
//! [`Skarn::run_action`], which binds, the IPC and `skarn msg` share.
//!
//! [`workspace_action`] takes them out of `skarn-ipc`'s [`Action`] (which knows nothing of Skarn)
//! and [`Skarn::run_workspace_action`] runs them against the model. Outputs are named by
//! [`OutputRef`]s, resolved against the model's outputs ([`resolve_output`]): a name, `"focused"`,
//! `"next"` and `"previous"` in layout order (wrapping), or a direction from the focused output.
//! Failures are the codes of 01 §4.2; a window named by an `id` the toplevel list does not know is
//! `no-such-window`, and one left out while no window has the keyboard is `no-focused-window`.
//! The session being locked is not an error: the actions apply and the lock keeps the keyboard.

use skarn_ipc::{action::Direction, Action, ActionReply, ErrorBody, ErrorCode, OutputRef, WindowId, WorkspaceRef};
use smithay::{
    desktop::Window,
    utils::{Logical, Point, Rectangle},
};
use tracing::debug;

use super::model::{WorkspaceError, WorkspaceId};
use super::reference::WorkspaceTarget;
use super::ActivationSource;
use crate::state::Skarn;

/// A workspace or output action, as [`Skarn::run_workspace_action`] takes it.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkspaceAction {
    /// `focus-workspace`, on `output` when given.
    Focus {
        workspace: WorkspaceRef,
        output: Option<OutputRef>,
    },
    /// `move-window-to-workspace`: the window `id` (else the focused one) and its family.
    MoveWindow {
        id: Option<WindowId>,
        workspace: WorkspaceRef,
        follow: bool,
    },
    /// `move-window-to-output`: to the active workspace of `output`.
    MoveWindowToOutput {
        id: Option<WindowId>,
        output: OutputRef,
        follow: bool,
    },
    /// `toggle-special-workspace`, over `output` when given.
    ToggleSpecial { name: String, output: Option<OutputRef> },
    /// `rename-workspace`; `None` or `""` removes the name.
    Rename {
        workspace: Option<WorkspaceRef>,
        name: Option<String>,
    },
    /// `move-workspace-to-output`.
    MoveToOutput {
        workspace: Option<WorkspaceRef>,
        output: OutputRef,
    },
    /// `focus-output`.
    FocusOutput { output: OutputRef, warp_pointer: bool },
}

/// The workspace action `action` is, if it is one.
pub fn workspace_action(action: &Action) -> Option<WorkspaceAction> {
    Some(match action {
        Action::FocusWorkspace { workspace, output } => WorkspaceAction::Focus {
            workspace: workspace.clone(),
            output: output.clone(),
        },
        Action::MoveWindowToWorkspace { workspace, id, follow } => WorkspaceAction::MoveWindow {
            id: id.clone(),
            workspace: workspace.clone(),
            follow: *follow,
        },
        Action::MoveWindowToOutput { output, id, follow } => WorkspaceAction::MoveWindowToOutput {
            id: id.clone(),
            output: output.clone(),
            follow: *follow,
        },
        Action::ToggleSpecialWorkspace { name, output } => WorkspaceAction::ToggleSpecial {
            name: name.clone(),
            output: output.clone(),
        },
        Action::RenameWorkspace { name, workspace } => WorkspaceAction::Rename {
            workspace: workspace.clone(),
            name: name.clone(),
        },
        Action::MoveWorkspaceToOutput { output, workspace } => WorkspaceAction::MoveToOutput {
            workspace: workspace.clone(),
            output: output.clone(),
        },
        Action::FocusOutput { output, warp_pointer } => WorkspaceAction::FocusOutput {
            output: output.clone(),
            warp_pointer: *warp_pointer,
        },
        _ => return None,
    })
}

/// Why an output reference names no output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputRefError {
    /// No output is connected.
    NoOutputs,
    /// No output has that name, or none lies in that direction.
    NoSuchOutput,
    /// `"*"` names every output; these actions need one.
    All,
}

impl From<OutputRefError> for ErrorBody {
    fn from(err: OutputRefError) -> ErrorBody {
        match err {
            OutputRefError::NoOutputs => workspace_error(WorkspaceError::NoOutputs),
            OutputRefError::NoSuchOutput => workspace_error(WorkspaceError::NoSuchOutput),
            OutputRefError::All => ErrorBody::new(ErrorCode::InvalidParams, "`*` names every output; this needs one"),
        }
    }
}

/// The IPC's error for `err`.
pub fn workspace_error(err: WorkspaceError) -> ErrorBody {
    ErrorBody::new(err.code(), err.to_string())
}

/// The output `reference` names among `outputs` (connector names with their areas, in layout
/// order), relative to the `focused` one where it is relative: `"next"` and `"previous"` in
/// layout order, wrapping; a direction, the nearest output whose centre lies that way, those
/// that face the focused output across the edge first.
pub fn resolve_output(
    outputs: &[(String, Rectangle<i32, Logical>)],
    focused: Option<&str>,
    reference: &OutputRef,
) -> Result<String, OutputRefError> {
    if outputs.is_empty() {
        return Err(OutputRefError::NoOutputs);
    }
    let focused_index = || {
        focused
            .and_then(|focused| outputs.iter().position(|(name, _)| name == focused))
            .ok_or(OutputRefError::NoOutputs)
    };
    let step = |delta: isize| -> Result<String, OutputRefError> {
        let index = focused_index()? as isize;
        let len = outputs.len() as isize;
        Ok(outputs[(index + delta).rem_euclid(len) as usize].0.clone())
    };
    match reference {
        OutputRef::Name(name) => outputs
            .iter()
            .find(|(output, _)| output == name)
            .map(|(output, _)| output.clone())
            .ok_or(OutputRefError::NoSuchOutput),
        OutputRef::Focused => Ok(outputs[focused_index()?].0.clone()),
        OutputRef::All => Err(OutputRefError::All),
        OutputRef::Next => step(1),
        OutputRef::Previous => step(-1),
        OutputRef::Direction(direction) => {
            let from = outputs[focused_index()?].1;
            outputs
                .iter()
                .filter_map(|(name, area)| Some((direction_score(from, *area, *direction)?, name)))
                .min_by_key(|(score, _)| *score)
                .map(|(_, name)| name.clone())
                .ok_or(OutputRefError::NoSuchOutput)
        }
    }
}

/// How far `to` is from `from` going `direction`: `None` unless it lies wholly beyond `from`'s
/// edge that way; else (whether they fail to face each other across that edge, the gap between
/// the edges, the distance between their centres across the direction), smaller being nearer.
fn direction_score(
    from: Rectangle<i32, Logical>,
    to: Rectangle<i32, Logical>,
    direction: Direction,
) -> Option<(bool, i64, i64)> {
    let centre = |area: Rectangle<i32, Logical>| {
        Point::<i64, Logical>::from((
            i64::from(area.loc.x) * 2 + i64::from(area.size.w),
            i64::from(area.loc.y) * 2 + i64::from(area.size.h),
        ))
    };
    let (a, b) = (centre(from), centre(to));
    let x = |area: Rectangle<i32, Logical>| (i64::from(area.loc.x), i64::from(area.loc.x) + i64::from(area.size.w));
    let y = |area: Rectangle<i32, Logical>| (i64::from(area.loc.y), i64::from(area.loc.y) + i64::from(area.size.h));
    let (gap, across) = match direction {
        Direction::Left => (x(from).0 - x(to).1, b.y - a.y),
        Direction::Right => (x(to).0 - x(from).1, b.y - a.y),
        Direction::Up => (y(from).0 - y(to).1, b.x - a.x),
        Direction::Down => (y(to).0 - y(from).1, b.x - a.x),
    };
    if gap < 0 {
        return None;
    }
    let along = gap;
    let overlap =
        |start: i32, length: i32, other: i32, other_length: i32| start < other + other_length && other < start + length;
    let faces = match direction {
        Direction::Left | Direction::Right => overlap(from.loc.y, from.size.h, to.loc.y, to.size.h),
        Direction::Up | Direction::Down => overlap(from.loc.x, from.size.w, to.loc.x, to.size.w),
    };
    Some((!faces, along, across.abs()))
}

impl Skarn {
    /// Runs a workspace or output action (see the [module docs](self)); `source` is logged when
    /// it activates a window. The reply names the workspace, output and window it acted on.
    pub fn run_workspace_action(
        &mut self,
        action: &WorkspaceAction,
        source: ActivationSource,
    ) -> Result<ActionReply, ErrorBody> {
        match action {
            WorkspaceAction::Focus { workspace, output } => {
                if let Some(output) = output {
                    self.focus_output_named(output)?;
                }
                let changes = self
                    .workspaces
                    .set
                    .focus(&WorkspaceTarget::Ref(workspace.clone()))
                    .map_err(workspace_error)?;
                // A step with `+1` or `-1` slides the way it steps, also where it wraps round.
                let hint = match workspace {
                    WorkspaceRef::Relative { delta, .. } => Some(delta.signum()),
                    _ => None,
                };
                self.anim.set_hint(hint);
                self.apply_workspace_changes(changes);
                self.anim.set_hint(None);
                Ok(self.focused_reply())
            }
            WorkspaceAction::MoveWindow { id, workspace, follow } => {
                let window = self.action_window(id.as_deref())?;
                self.move_window_to_workspace(&window, &WorkspaceTarget::Ref(workspace.clone()), *follow)
                    .map_err(workspace_error)?;
                Ok(self.window_reply(&window))
            }
            WorkspaceAction::MoveWindowToOutput { id, output, follow } => {
                let window = self.action_window(id.as_deref())?;
                let name = self.resolve_output_ref(output)?;
                let active = self
                    .workspaces
                    .set
                    .slot(&name)
                    .map(|slot| slot.active)
                    .ok_or_else(|| workspace_error(WorkspaceError::NoSuchOutput))?;
                // Not through the model's `follow`, which would bring that output's workspace to
                // the focused output: the focus goes to the output instead.
                self.move_window_to_workspace(&window, &WorkspaceTarget::Id(active), false)
                    .map_err(workspace_error)?;
                if *follow {
                    self.activate_window(&window, source);
                }
                let mut reply = self.window_reply(&window);
                reply.output = Some(name);
                Ok(reply)
            }
            WorkspaceAction::ToggleSpecial { name, output } => {
                if let Some(output) = output {
                    self.focus_output_named(output)?;
                }
                let changes = self.workspaces.set.toggle_special(name).map_err(workspace_error)?;
                self.apply_workspace_changes(changes);
                let reply = ActionReply {
                    workspace: self
                        .workspaces
                        .set
                        .iter()
                        .find(|ws| ws.is_special() && ws.reference().to_string() == format!("special:{name}"))
                        .map(|ws| ws.reference().to_string()),
                    ..self.focused_reply()
                };
                Ok(reply)
            }
            WorkspaceAction::Rename { workspace, name } => {
                let id = self.action_workspace(workspace.as_ref())?;
                let changes = self.workspaces.set.rename(id, name.clone()).map_err(workspace_error)?;
                self.apply_workspace_changes(changes);
                Ok(self.workspace_reply(id))
            }
            WorkspaceAction::MoveToOutput { workspace, output } => {
                let id = self.action_workspace(workspace.as_ref())?;
                let name = self.resolve_output_ref(output)?;
                let changes = self.workspaces.set.move_to_output(id, &name).map_err(workspace_error)?;
                self.apply_workspace_changes(changes);
                let mut reply = self.workspace_reply(id);
                reply.output = Some(name);
                Ok(reply)
            }
            WorkspaceAction::FocusOutput { output, warp_pointer } => {
                let name = self.resolve_output_ref(output)?;
                self.focus_output(&name, *warp_pointer).map_err(workspace_error)?;
                Ok(self.focused_reply())
            }
        }
    }

    /// `focus-output` (01 §3.8): `name` becomes the focused output and what it shows gets the
    /// keyboard; with `warp` the pointer goes to the middle of its work area, unless it is on it
    /// already (else the next motion would take the focus back, with
    /// `[workspaces] focus_follows_pointer`).
    pub fn focus_output(&mut self, name: &str, warp: bool) -> Result<(), WorkspaceError> {
        let changes = self.workspaces.set.focus_output(name)?;
        self.apply_workspace_changes(changes);
        let Some(output) = self.output_named(name) else {
            return Ok(());
        };
        let on_it = self
            .space
            .output_under(self.pointer.current_location())
            .any(|under| *under == output);
        if warp && !on_it {
            if let Some(area) = self.work_area(&output) {
                let centre = area.loc.to_f64() + area.size.to_f64().downscale(2.0).to_point();
                debug!(output = name, ?centre, "pointer warped to the focused output");
                self.warp_pointer(centre);
            }
        }
        Ok(())
    }

    /// Makes the output `reference` names the focused output for the action that follows (the
    /// `output` field of `focus-workspace` and `toggle-special-workspace`, contract A5).
    fn focus_output_named(&mut self, reference: &OutputRef) -> Result<(), ErrorBody> {
        let name = self.resolve_output_ref(reference)?;
        let changes = self.workspaces.set.keyboard_on(&name);
        self.apply_workspace_changes(changes);
        Ok(())
    }

    /// The output `reference` names ([`resolve_output`]).
    pub(crate) fn resolve_output_ref(&self, reference: &OutputRef) -> Result<String, ErrorBody> {
        let set = &self.workspaces.set;
        let outputs: Vec<(String, Rectangle<i32, Logical>)> = set
            .outputs()
            .iter()
            .map(|slot| (slot.name.clone(), slot.area))
            .collect();
        Ok(resolve_output(&outputs, set.focused_output(), reference)?)
    }

    /// The window an action names by `id`, else the one holding the keyboard focus.
    fn action_window(&self, id: Option<&str>) -> Result<Window, ErrorBody> {
        match id {
            Some(id) => self
                .capture
                .toplevel(id)
                .map(|info| info.window.clone())
                .ok_or_else(|| workspace_error(WorkspaceError::NoSuchWindow)),
            None => self
                .focused_window()
                .ok_or_else(|| workspace_error(WorkspaceError::NoFocusedWindow)),
        }
    }

    /// The workspace an action names, else the focused output's active one.
    fn action_workspace(&self, reference: Option<&WorkspaceRef>) -> Result<WorkspaceId, ErrorBody> {
        let set = &self.workspaces.set;
        match reference {
            Some(reference) => set
                .resolve_existing(&WorkspaceTarget::Ref(reference.clone()))
                .map_err(workspace_error),
            None => set
                .focused_output()
                .and_then(|output| set.slot(output))
                .map(|slot| slot.active)
                .ok_or_else(|| workspace_error(WorkspaceError::NoOutputs)),
        }
    }

    /// The reply naming what the focused output shows on top, and the output.
    fn focused_reply(&self) -> ActionReply {
        let set = &self.workspaces.set;
        let output = set.focused_output().map(str::to_owned);
        let workspace = output
            .as_deref()
            .and_then(|output| set.slot(output))
            .and_then(|slot| set.get(slot.special.unwrap_or(slot.active)))
            .map(|ws| ws.reference().to_string());
        ActionReply {
            workspace,
            output,
            ..ActionReply::default()
        }
    }

    /// The reply naming workspace `id` and its output.
    fn workspace_reply(&self, id: WorkspaceId) -> ActionReply {
        let ws = self.workspaces.set.get(id);
        ActionReply {
            workspace: ws.map(|ws| ws.reference().to_string()),
            output: ws.and_then(|ws| ws.output.clone()),
            ..ActionReply::default()
        }
    }

    /// The reply naming `window` (when it is listed), its workspace and that workspace's output.
    fn window_reply(&self, window: &Window) -> ActionReply {
        let mut reply = self
            .workspaces
            .set
            .workspace_of(window)
            .map(|id| self.workspace_reply(id))
            .unwrap_or_default();
        reply.window = self.ipc_window_id(window);
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// Three outputs: DP-1 in the middle, HDMI-A-1 left of it (lower), DP-2 right of it, and
    /// DP-3 above DP-2, in layout order.
    fn layout() -> Vec<(String, Rectangle<i32, Logical>)> {
        vec![
            ("HDMI-A-1".into(), rect(-1920, 200, 1920, 1080)),
            ("DP-1".into(), rect(0, 0, 2560, 1440)),
            ("DP-2".into(), rect(2560, 0, 1920, 1080)),
            ("DP-3".into(), rect(2560, -1080, 1920, 1080)),
        ]
    }

    fn resolve(focused: &str, reference: &str) -> Result<String, OutputRefError> {
        resolve_output(&layout(), Some(focused), &reference.parse().unwrap())
    }

    #[test]
    fn names_and_the_focused_output_resolve_as_they_are() {
        assert_eq!(resolve("DP-1", "DP-2"), Ok("DP-2".into()));
        assert_eq!(resolve("DP-1", "focused"), Ok("DP-1".into()));
        assert_eq!(resolve("DP-1", "HDMI-A-2"), Err(OutputRefError::NoSuchOutput));
        assert_eq!(resolve("DP-1", "*"), Err(OutputRefError::All));
        assert_eq!(
            resolve_output(&[], None, &OutputRef::Focused),
            Err(OutputRefError::NoOutputs)
        );
    }

    #[test]
    fn next_and_previous_go_round_in_layout_order() {
        assert_eq!(resolve("DP-1", "next"), Ok("DP-2".into()));
        assert_eq!(resolve("DP-3", "next"), Ok("HDMI-A-1".into()));
        assert_eq!(resolve("HDMI-A-1", "previous"), Ok("DP-3".into()));
        assert_eq!(resolve("DP-2", "previous"), Ok("DP-1".into()));
    }

    #[test]
    fn a_direction_finds_the_nearest_output_facing_that_way() {
        assert_eq!(resolve("DP-1", "left"), Ok("HDMI-A-1".into()));
        // DP-2 faces DP-1 across its right edge; DP-3 lies right too, but above it.
        assert_eq!(resolve("DP-1", "right"), Ok("DP-2".into()));
        assert_eq!(resolve("DP-2", "up"), Ok("DP-3".into()));
        assert_eq!(resolve("DP-3", "down"), Ok("DP-2".into()));
        assert_eq!(resolve("HDMI-A-1", "right"), Ok("DP-1".into()));
        // Nothing lies left of the leftmost output, nor below DP-1.
        assert_eq!(resolve("HDMI-A-1", "left"), Err(OutputRefError::NoSuchOutput));
        assert_eq!(resolve("DP-1", "down"), Err(OutputRefError::NoSuchOutput));
    }

    #[test]
    fn workspace_actions_are_taken_out_of_the_action_type() {
        let action: Action = r#"{"move-window-to-workspace": 3}"#.parse().unwrap();
        assert_eq!(
            workspace_action(&action),
            Some(WorkspaceAction::MoveWindow {
                id: None,
                workspace: WorkspaceRef::Number(3),
                follow: true,
            })
        );
        let action: Action = r#"{"focus-output": {"output": "left", "warp_pointer": false}}"#
            .parse()
            .unwrap();
        assert_eq!(
            workspace_action(&action),
            Some(WorkspaceAction::FocusOutput {
                output: OutputRef::Direction(Direction::Left),
                warp_pointer: false,
            })
        );
        assert_eq!(workspace_action(&Action::EXIT), None);
    }

    #[test]
    fn workspace_errors_carry_their_codes() {
        assert_eq!(workspace_error(WorkspaceError::NameTaken).code, ErrorCode::NameTaken);
        assert_eq!(ErrorBody::from(OutputRefError::All).code, ErrorCode::InvalidParams);
        assert_eq!(
            ErrorBody::from(OutputRefError::NoSuchOutput).code,
            ErrorCode::NoSuchOutput
        );
    }
}
