//! Running actions (02 §9.5, contract A22): [`Skarn::run_action`] is the one executor for
//! `[binds]`, the IPC's `action` and `batch` methods and binds an IPC key triggers.
//!
//! Its `match` is exhaustive over [`Action`], so a variant added to `skarn-ipc` does not compile
//! until it has an arm here. An action whose package has not landed answers `unsupported` with
//! `data.feature`; the package that owns its semantics (00 §1.4) replaces that one arm. Every
//! origin passes the same two checks first: the class the action needs must be allowed (binds
//! allow every class, they are the user's own config), and the two pointer-only actions answer
//! `invalid-params` (pointer binds start their grabs without coming through here, contract A34).
//!
//! The replies are what the actions acted on, where that is known without the IPC's window model;
//! binds ignore them, and an error from a bind (nothing focused, say) is logged at debug.

use std::fmt;

use serde_json::json;
use skarn_ipc::{model::Peer, Action, ActionReply, ClassSet, ErrorBody, ErrorCode, OutputRef};
use tracing::{error, info, trace};

use super::{ConnId, JobId};
use crate::state::{KeyboardFocusTarget, Skarn};

/// An error an action answers: its code, a message for people and, for some codes,
/// machine-readable `data` (`{"feature": …}` for `unsupported`, `{"class": …}` for
/// `permission-denied`).
pub type IpcError = ErrorBody;

/// Who runs an action, and what it may do.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionContext {
    pub origin: ActionOrigin,
    /// The classes the action may use: [`ClassSet::ALL`] for binds.
    pub allowed: ClassSet,
}

impl ActionContext {
    /// A `[binds]` entry pressed on a keyboard.
    pub fn bind() -> ActionContext {
        ActionContext {
            origin: ActionOrigin::Bind,
            allowed: ClassSet::ALL,
        }
    }
}

/// Where an action comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum ActionOrigin {
    /// A `[binds]` entry, pressed on a keyboard.
    Bind,
    /// The IPC's `action` or `batch` method on connection `conn`, whose admitted peer is `peer`.
    Ipc { conn: ConnId, peer: Peer },
    /// A `[binds]` entry fired by a `key` of IPC connection `conn` with `binds: true`: it runs
    /// with that connection's classes, not a bind's (02 §13.2 rule 6).
    SyntheticBind { conn: ConnId },
}

impl fmt::Display for ActionOrigin {
    /// For log lines: "exit requested by key binding", "… by IPC connection 3 (pid 4711, qs)".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionOrigin::Bind => f.write_str("key binding"),
            ActionOrigin::Ipc { conn, peer } => {
                write!(f, "IPC connection {conn}")?;
                match (peer.pid, peer.program.as_deref()) {
                    (Some(pid), Some(program)) => write!(f, " (pid {pid}, {program})"),
                    (Some(pid), None) => write!(f, " (pid {pid})"),
                    (None, Some(program)) => write!(f, " ({program})"),
                    (None, None) => Ok(()),
                }
            }
            ActionOrigin::SyntheticBind { conn } => write!(f, "key binding pressed by IPC connection {conn}"),
        }
    }
}

/// How an action went.
///
/// `Done` is large next to `Pending` (a reply can hold a screenshot's description), but a value
/// lives only from an arm to its caller, which is where it is answered; it is never stored.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum ActionStart {
    /// It is done: its reply, or why it failed.
    Done(Result<ActionReply, IpcError>),
    /// It completes later through the server's state (`IpcState::complete(job, result)`); binds
    /// ignore it.
    #[allow(dead_code)] // Constructed by the asynchronous arms (S1.IPC.6, S1.IPC.11, S1.SHOT.4).
    Pending(JobId),
}

/// The checks every origin passes before an action runs: the class it needs is allowed, and it
/// is not one of the pointer-only actions.
fn precheck(action: &Action, ctx: &ActionContext) -> Result<(), IpcError> {
    let class = action.class();
    if !ctx.allowed.contains(class) {
        return Err(IpcError::new(
            ErrorCode::PermissionDenied,
            format!("`{}` needs the {} class", action.name(), class.as_str()),
        )
        .with_data(json!({ "class": class.as_str() })));
    }
    if action.pointer_only() {
        return Err(pointer_binds_only(action));
    }
    Ok(())
}

/// The answer to `move-window-interactive` and `resize-window-interactive` from anything but a
/// pointer bind (contract A34).
fn pointer_binds_only(action: &Action) -> IpcError {
    IpcError::new(
        ErrorCode::InvalidParams,
        format!("`{}` is for pointer binds only", action.name()),
    )
}

/// The answer of an action whose package has not landed yet (contract A22).
fn unsupported(feature: &str) -> ActionStart {
    ActionStart::Done(Err(IpcError::new(
        ErrorCode::Unsupported,
        format!("{feature} is not supported by this build of Skarn yet"),
    )
    .with_data(json!({ "feature": feature }))))
}

fn done() -> ActionStart {
    ActionStart::Done(Ok(ActionReply::default()))
}

fn no_focused_window(what: &str) -> ActionStart {
    ActionStart::Done(Err(IpcError::new(
        ErrorCode::NoFocusedWindow,
        format!("{what}: no window has the keyboard focus"),
    )))
}

impl Skarn {
    /// Runs `action` for `ctx`'s origin (see the [module docs](self)).
    pub fn run_action(&mut self, action: &Action, ctx: &ActionContext) -> ActionStart {
        if let Err(err) = precheck(action, ctx) {
            return ActionStart::Done(Err(err));
        }
        let origin = &ctx.origin;
        match action {
            // Session and processes.
            Action::Exit {} => {
                info!("exit requested by {origin}");
                self.running = false;
                self.loop_signal.stop();
                done()
            }
            Action::Vt { vt } => {
                self.switch_vt(*vt);
                done()
            }
            Action::ReloadConfig {} => {
                info!("config reload requested by {origin}");
                self.reload_config();
                done()
            }
            Action::Spawn { command, cwd, env } => {
                if cwd.is_some() || env.is_some() {
                    return unsupported("spawn-cwd-env");
                }
                self.spawn(command);
                done()
            }
            Action::EmitEvent { .. } => unsupported("emit-event"),

            // Windows: the existing actions on the focused window.
            Action::CloseWindow { id: None } => self.close_focused_window(),
            Action::ToggleMaximize {} => match self.focused_window() {
                Some(window) => {
                    self.toggle_maximize(&window);
                    done()
                }
                None => no_focused_window("toggle-maximize"),
            },
            Action::ToggleFullscreen {} => match self.focused_window() {
                Some(window) => {
                    self.toggle_fullscreen(&window);
                    done()
                }
                None => no_focused_window("toggle-fullscreen"),
            },
            Action::MinimizeWindow { state, id: None } => match self.focused_window() {
                // The focused window is shown, so "toggle" minimizes it and "off" leaves it.
                Some(window) => {
                    if state.apply(false) {
                        self.minimize_window(&window);
                    }
                    done()
                }
                None => no_focused_window("minimize-window"),
            },
            Action::CycleWindow {} => {
                self.cycle_window();
                done()
            }
            Action::RestoreWindow { id: None } => {
                self.restore_last_minimized();
                done()
            }
            // Windows by id need the IPC's window model (S1.IPC.4, S1.IPC.6).
            Action::CloseWindow { id: Some(_) }
            | Action::MinimizeWindow { id: Some(_), .. }
            | Action::RestoreWindow { id: Some(_) } => unsupported("window-ids"),
            Action::FocusWindow { .. } => unsupported("focus-window"),
            Action::FocusWindowDirection { .. } => unsupported("focus-window-direction"),
            Action::FocusWindowPrevious {} => unsupported("focus-window-previous"),
            Action::KillWindow { .. } => unsupported("kill-window"),
            Action::MoveWindow { .. } => unsupported("move-window"),
            Action::ResizeWindow { .. } => unsupported("resize-window"),
            Action::SetWindowGeometry { .. } => unsupported("set-window-geometry"),
            Action::CentreWindow { .. } => unsupported("centre-window"),
            Action::MaximizeWindow { .. } => unsupported("maximize-window"),
            Action::FullscreenWindow { .. } => unsupported("fullscreen-window"),
            Action::RaiseWindow { .. } => unsupported("raise-window"),
            Action::LowerWindow { .. } => unsupported("lower-window"),
            Action::SetWindowUrgent { .. } => unsupported("set-window-urgent"),
            Action::TagWindow { .. } => unsupported("tag-window"),

            // Workspaces and the focused output (01 §4.1, `crate::workspace::actions`).
            Action::MoveWindowToWorkspace { .. }
            | Action::MoveWindowToOutput { .. }
            | Action::FocusWorkspace { .. }
            | Action::ToggleSpecialWorkspace { .. }
            | Action::RenameWorkspace { .. }
            | Action::MoveWorkspaceToOutput { .. }
            | Action::FocusOutput { .. } => {
                let Some(workspace_action) = crate::workspace::actions::workspace_action(action) else {
                    return unsupported("workspaces");
                };
                let source = match origin {
                    ActionOrigin::Bind => crate::workspace::ActivationSource::Bind,
                    ActionOrigin::Ipc { .. } | ActionOrigin::SyntheticBind { .. } => {
                        crate::workspace::ActivationSource::Ipc
                    }
                };
                ActionStart::Done(self.run_workspace_action(&workspace_action, source))
            }

            // Outputs and keyboard.
            Action::SetOutputPower { state, output } => {
                let cause = match origin {
                    ActionOrigin::Bind => crate::power::PowerCause::Bind,
                    ActionOrigin::Ipc { .. } | ActionOrigin::SyntheticBind { .. } => crate::power::PowerCause::Ipc,
                };
                info!(state = state.as_str(), %output, "output power requested by {origin}");
                ActionStart::Done(self.set_output_power_action(*state, output, cause))
            }
            Action::ConfigureOutput(_) => unsupported("configure-output"),
            Action::ToggleHdr { output } => {
                // `"*"` keeps its old meaning, the output under the pointer (00 §1.4). The other
                // references need the focused output (the workspaces).
                let name = match output {
                    OutputRef::All => "*",
                    OutputRef::Name(name) => name.as_str(),
                    _ => return unsupported("output-references"),
                };
                info!(output = name, "hdr toggle requested by {origin}");
                self.toggle_hdr(name);
                done()
            }
            Action::InhibitIdle { .. } => unsupported("idle-inhibit"),
            Action::SwitchKeyboardLayout { .. } => unsupported("switch-keyboard-layout"),
            Action::ToggleShortcutsInhibit {} => unsupported("shortcuts-inhibit"),

            // Synthetic input (02 §13; the typist is S1.IPC.11). IPC only: binds cannot hold them.
            Action::PointerMove { .. }
            | Action::PointerMoveRelative { .. }
            | Action::PointerButton { .. }
            | Action::PointerScroll { .. }
            | Action::Key { .. }
            | Action::ReleaseInput {} => self.synthetic_ipc_action(action, ctx),
            Action::SendKeys { .. } | Action::Type { .. } => unsupported("typist"),

            // Capture.
            Action::Screenshot(_) => unsupported("screenshot"),
            Action::StopSharing {} => {
                let stopped = self.capture.active_sessions();
                info!(sessions = stopped, "stop sharing requested by {origin}");
                // The applications are told their sessions stopped; the capture pass then tells
                // the sharing indicator, which goes.
                self.capture.stop_all();
                ActionStart::Done(Ok(ActionReply {
                    stopped: Some(u32::try_from(stopped).unwrap_or(u32::MAX)),
                    ..ActionReply::default()
                }))
            }
            Action::StopCapture { .. } => unsupported("stop-capture"),

            // Pointer binds only (`precheck` answers them first): pointer binds start their grabs
            // without coming through here.
            Action::MoveWindowInteractive {} | Action::ResizeWindowInteractive {} => {
                ActionStart::Done(Err(pointer_binds_only(action)))
            }
        }
    }

    /// Asks the keyboard-focused toplevel to close (`xdg_toplevel.close`); popups and an empty
    /// focus are refused.
    fn close_focused_window(&mut self) -> ActionStart {
        let focus = self.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus());
        match focus {
            Some(KeyboardFocusTarget::Window(window)) => {
                info!("closing the focused window");
                crate::window::send_close(&window);
                done()
            }
            Some(KeyboardFocusTarget::Popup(_)) => {
                trace!("close-window ignored: a popup has the focus");
                no_focused_window("close-window")
            }
            Some(KeyboardFocusTarget::Layer(_)) => {
                trace!("close-window ignored: a layer surface has the focus");
                no_focused_window("close-window")
            }
            None => no_focused_window("close-window"),
        }
    }

    /// Switches to virtual terminal `vt` (the `vt` action and the `Ctrl+Alt+F1..F12` keys).
    pub fn switch_vt(&mut self, vt: i32) {
        info!(vt, "switching virtual terminal");
        if let Err(err) = self.backend.change_vt(vt) {
            error!(vt, "failed to switch virtual terminal: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_ipc::{Class, WorkspaceRef};

    use super::*;

    fn ipc(allowed: &[Class]) -> ActionContext {
        let mut set = ClassSet::NONE;
        for class in allowed {
            set.insert(*class);
        }
        ActionContext {
            origin: ActionOrigin::Bind,
            allowed: set,
        }
    }

    #[test]
    fn binds_may_run_every_bindable_action() {
        let bind = ActionContext::bind();
        for action in [
            "exit",
            "reload-config",
            "close-window",
            "stop-sharing",
            "toggle-maximize",
        ] {
            let action: Action = action.parse().unwrap();
            assert_eq!(precheck(&action, &bind), Ok(()), "{action}");
        }
        let workspace = Action::FocusWorkspace {
            workspace: WorkspaceRef::Number(3),
            output: None,
        };
        assert_eq!(precheck(&workspace, &bind), Ok(()));
    }

    #[test]
    fn a_missing_class_is_permission_denied_with_the_class() {
        let err = precheck(&Action::EXIT, &ipc(&[Class::Read, Class::Window])).unwrap_err();
        assert_eq!(err.code, ErrorCode::PermissionDenied);
        assert_eq!(err.data, Some(json!({ "class": "session" })));
        let spawn: Action = r#"{"spawn":"kitty"}"#.parse().unwrap();
        assert_eq!(
            precheck(&spawn, &ipc(&[Class::Session])).unwrap_err().data,
            Some(json!({ "class": "exec" }))
        );
        assert_eq!(precheck(&spawn, &ipc(&[Class::Exec])), Ok(()));
    }

    #[test]
    fn pointer_only_actions_are_invalid_params_from_every_origin() {
        for action in [Action::MoveWindowInteractive {}, Action::ResizeWindowInteractive {}] {
            let err = precheck(&action, &ActionContext::bind()).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidParams, "{action}");
            assert!(err.message.contains("pointer binds only"), "{}", err.message);
            assert_eq!(
                precheck(&action, &ipc(&[Class::Window])).unwrap_err().code,
                ErrorCode::InvalidParams
            );
        }
    }

    #[test]
    fn unsupported_names_the_feature() {
        let ActionStart::Done(Err(err)) = unsupported("workspaces") else {
            panic!("unsupported must fail at once")
        };
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(err.data, Some(json!({ "feature": "workspaces" })));
    }
}
