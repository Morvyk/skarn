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
//! The replies are what the actions acted on (02 §9.8: the window's id, the new layout, the
//! spawned pid, …); binds ignore them, and an error from a bind (nothing focused, say) is logged
//! at debug.
//!
//! A window action names its window by `id`, the identifier the toplevel lists and the IPC's
//! `windows` give it, or acts on the window holding the keyboard focus (a menu's window for a
//! menu): an unknown id is `no-such-window`, no focused window `no-focused-window`. The window may
//! be anywhere: placing a window on a hidden workspace or minimized changes where it returns to
//! ([`Skarn::place_window`]), and focusing one shows it ([`Skarn::activate_window`], contract A6).
//! `kill-window` is the one window action that may answer later: an X11 window whose client's
//! pid the X11 helper has not reported yet waits for it (and falls back to `XKillClient`).

use std::{fmt, path::Path};

use serde_json::{json, Value};
use skarn_ipc::{
    action::{
        BlurState, Command, Dimension, Direction, LayoutRef, MediaCommand, OpacityArg, PanelPopupName, Signal, Toggle,
    },
    model::Peer,
    Action, ActionReply, ClassSet, ErrorBody, ErrorCode, Event, OutputRef,
};
use skarn_panel_proto::panel::MprisCmd;
use smithay::{
    desktop::{Window, WindowSurface},
    input::keyboard::Layout,
    reexports::wayland_server::Resource,
    utils::{IsAlive, Logical, Point, Size},
};
use tracing::{debug, error, info, trace};

use super::{window_data::IpcWindowData, ConnId, JobId};
use crate::{
    client::ClientState,
    effects::window::BlurRequest,
    hooks::WindowChange,
    panel::apply::PanelToggle,
    state::{KeyboardFocusTarget, Skarn},
    window as win,
    workspace::{actions::workspace_error, reference::WorkspaceTarget, ActivationSource},
};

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
    ActionStart::Done(Err(unsupported_error(feature)))
}

/// [`unsupported`]'s error.
fn unsupported_error(feature: &str) -> IpcError {
    IpcError::new(
        ErrorCode::Unsupported,
        format!("{feature} is not supported by this build of Skarn yet"),
    )
    .with_data(json!({ "feature": feature }))
}

/// What the `media` action asks a player (S2 A5 → 01's `MprisCmd`). MPRIS's `Stop` is not
/// offered to the panel (a stopped player drops its track, which the media card would lose), so
/// `stop` pauses.
pub(crate) fn mpris_command(command: MediaCommand) -> MprisCmd {
    match command {
        MediaCommand::PlayPause => MprisCmd::PlayPause,
        MediaCommand::Next => MprisCmd::Next,
        MediaCommand::Previous => MprisCmd::Previous,
        MediaCommand::Stop => MprisCmd::Pause,
    }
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

/// What most arms answer: their reply, or why they failed.
type ActionResult = Result<ActionReply, IpcError>;

fn invalid_params(message: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::InvalidParams, message)
}

fn no_such_window(id: &str) -> IpcError {
    IpcError::new(ErrorCode::NoSuchWindow, format!("no window `{id}`")).with_data(json!({ "id": id }))
}

/// Moving or resizing a fullscreen window is refused: its place and size are its output's.
fn fullscreen_refused(what: &str) -> IpcError {
    IpcError::new(
        ErrorCode::Unsupported,
        format!("{what}: the window is fullscreen; take it out of fullscreen first"),
    )
    .with_data(json!({ "feature": "fullscreen-geometry" }))
}

fn no_pid(message: impl Into<String>) -> IpcError {
    IpcError::new(ErrorCode::NoPid, message)
}

fn io_error(what: &str, err: impl fmt::Display) -> IpcError {
    IpcError::new(ErrorCode::IoError, format!("{what}: {err}"))
}

/// How a window an action focuses is activated, for the log lines of
/// [`Skarn::activate_window`].
fn activation_source(origin: &ActionOrigin) -> ActivationSource {
    match origin {
        ActionOrigin::Bind => ActivationSource::Bind,
        ActionOrigin::Ipc { .. } | ActionOrigin::SyntheticBind { .. } => ActivationSource::Ipc,
    }
}

/// The longest `emit-event` name, in bytes.
const MAX_EVENT_NAME: usize = 64;
/// The largest `emit-event` payload, as JSON.
const MAX_EVENT_DATA: usize = 16 * 1024;
/// The longest window tag, in bytes.
const MAX_TAG: usize = 64;
/// Tags one window may carry.
const MAX_TAGS: usize = 32;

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
                ActionStart::Done(match self.try_reload_config() {
                    Ok(()) => Ok(ActionReply {
                        config: Some(self.ipc_config_info()),
                        ..ActionReply::default()
                    }),
                    Err(err) => Err(IpcError::new(ErrorCode::ConfigError, err)),
                })
            }
            Action::Spawn { command, cwd, env } => {
                let env: Vec<(&str, &str)> = env
                    .iter()
                    .flatten()
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                ActionStart::Done(self.spawn_action(command, cwd.as_deref(), &env))
            }
            Action::EmitEvent { name, data } => ActionStart::Done(self.emit_event(name, data, origin)),

            // Windows.
            Action::FocusWindow {
                id,
                app_id,
                title,
                raise,
                warp_pointer,
            } => {
                let selector = Selector {
                    id: id.as_deref(),
                    app_id: app_id.as_deref(),
                    title: title.as_deref(),
                };
                ActionStart::Done(self.focus_window_action(&selector, *raise, *warp_pointer, origin))
            }
            Action::FocusWindowDirection { direction } => {
                ActionStart::Done(self.focus_window_direction(*direction, origin))
            }
            Action::FocusWindowPrevious {} => ActionStart::Done(self.focus_window_previous(origin)),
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
            Action::MinimizeWindow { state, id } => {
                ActionStart::Done(self.minimize_window_action(*state, id.as_deref(), origin))
            }
            Action::CycleWindow {} => {
                self.cycle_window();
                done()
            }
            Action::SwitchWindow { direction } => ActionStart::Done(self.switcher_action(*direction, ctx)),
            Action::RestoreWindow { id: None } => {
                self.restore_last_minimized();
                done()
            }
            Action::RestoreWindow { id: Some(id) } => ActionStart::Done(self.restore_window_action(id, origin)),
            Action::CloseWindow { id: Some(id) } => {
                ActionStart::Done(self.target_window(Some(id), "close-window").map(|window| {
                    info!("closing a window, requested by {origin}");
                    self.anim_close_requested(&window);
                    win::send_close(&window);
                    self.reply_window(&window)
                }))
            }
            Action::KillWindow { id, signal } => match self.target_window(id.as_deref(), "kill-window") {
                Ok(window) => self.kill_window(&window, *signal, ctx),
                Err(err) => ActionStart::Done(Err(err)),
            },
            Action::MoveWindow { id, x, y, relative } => {
                ActionStart::Done(self.move_window_action(id.as_deref(), (*x, *y).into(), *relative))
            }
            Action::ResizeWindow { id, width, height } => {
                ActionStart::Done(self.resize_window_action(id.as_deref(), *width, *height))
            }
            Action::SetWindowGeometry {
                id,
                x,
                y,
                width,
                height,
            } => ActionStart::Done(self.set_window_geometry_action(id.as_deref(), (*x, *y).into(), (*width, *height))),
            Action::CentreWindow { id } => ActionStart::Done(self.centre_window_action(id.as_deref())),
            Action::MaximizeWindow { state, id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "maximize-window").map(|window| {
                    let maximized = win::is_maximized(&window);
                    match (maximized, state.apply(maximized)) {
                        (false, true) => self.maximize_window(&window),
                        (true, false) => self.unmaximize_window(&window),
                        _ => {}
                    }
                    self.reply_window(&window)
                }))
            }
            Action::FullscreenWindow { state, id, output } => {
                ActionStart::Done(self.fullscreen_window_action(*state, id.as_deref(), output.as_ref(), origin))
            }
            Action::SnapWindow { target, id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "snap-window").map(|window| {
                    self.snap_window_to(&window, *target);
                    self.reply_window(&window)
                }))
            }
            Action::RaiseWindow { id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "raise-window").map(|window| {
                    self.raise_window(&window);
                    self.reply_window(&window)
                }))
            }
            Action::LowerWindow { id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "lower-window").map(|window| {
                    self.lower_window(&window);
                    self.reply_window(&window)
                }))
            }
            Action::SetWindowUrgent { state, id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "set-window-urgent").map(|window| {
                    if win::set_urgent(&window, state.apply(win::is_urgent(&window))) {
                        self.on_window_changed(&window, WindowChange::URGENT);
                    }
                    self.reply_window(&window)
                }))
            }
            Action::TagWindow { tag, state, id } => {
                ActionStart::Done(self.tag_window_action(tag, *state, id.as_deref()))
            }
            Action::SetWindowOpacity { opacity, id } => {
                ActionStart::Done(self.set_window_opacity_action(*opacity, id.as_deref()))
            }
            Action::SetWindowBlur { state, id } => {
                ActionStart::Done(self.set_window_blur_action(*state, id.as_deref()))
            }
            Action::SetWindowAlwaysOnTop { state, id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "set-window-always-on-top").map(|window| {
                    self.set_window_on_top(&window, state.apply(win::is_on_top(&window)));
                    self.reply_window(&window)
                }))
            }
            Action::SetWindowPinned { state, id } => {
                ActionStart::Done(self.target_window(id.as_deref(), "set-window-pinned").map(|window| {
                    self.set_window_pinned(&window, state.apply(win::is_pinned(&window)));
                    self.reply_window(&window)
                }))
            }
            Action::SetWindowNoScreencast { state, id, app } => ActionStart::Done(
                self.target_window(id.as_deref(), "set-window-no-screencast")
                    .map(|window| {
                        if *app {
                            self.set_app_no_screencast(&window, *state);
                        } else {
                            self.set_window_no_screencast(&window, state.apply(win::no_screencast(&window)));
                        }
                        self.reply_window(&window)
                    }),
            ),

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
                if let Err(err) = self.output_preview_writer_allowed() { return ActionStart::Done(Err(err)); }
                let cause = match origin {
                    ActionOrigin::Bind => crate::power::PowerCause::Bind,
                    ActionOrigin::Ipc { .. } | ActionOrigin::SyntheticBind { .. } => crate::power::PowerCause::Ipc,
                };
                info!(state = state.as_str(), %output, "output power requested by {origin}");
                ActionStart::Done(self.set_output_power_action(*state, output, cause))
            }
            Action::ConfigureOutput(configure) => {
                info!(output = configure.output, "output configuration requested by {origin}");
                ActionStart::Done(self.configure_output(configure))
            }
            Action::ToggleHdr { output } => {
                if let Err(err) = self.output_preview_writer_allowed() { return ActionStart::Done(Err(err)); }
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
            Action::InhibitIdle { state, reason } => {
                ActionStart::Done(self.inhibit_idle_action(*state, reason.as_deref(), origin))
            }
            Action::NightLight { state } => ActionStart::Done(self.night_light_action(*state)),
            Action::Zoom { change, output } => ActionStart::Done(self.zoom_action(*change, output.as_deref())),
            Action::SwitchKeyboardLayout { layout } => ActionStart::Done(self.switch_keyboard_layout(layout)),
            Action::ToggleShortcutsInhibit {} => match self.toggle_shortcuts_inhibit() {
                Some(toggled) => {
                    if !toggled {
                        debug!("toggle-shortcuts-inhibit: the focused surface inhibits nothing");
                    }
                    done()
                }
                None => ActionStart::Done(Err(IpcError::new(
                    ErrorCode::NoFocusedWindow,
                    "toggle-shortcuts-inhibit: nothing has the keyboard focus",
                ))),
            },

            // Synthetic input (02 §13). IPC only: binds cannot hold them.
            Action::PointerMove { .. }
            | Action::PointerMoveRelative { .. }
            | Action::PointerButton { .. }
            | Action::PointerScroll { .. }
            | Action::Key { .. }
            | Action::ReleaseInput {} => self.synthetic_ipc_action(action, ctx),
            Action::SendKeys { .. } | Action::Type { .. } => self.typist_action(action, ctx),

            // Capture.
            Action::Screenshot(spec) => self.screenshot_arm(spec, origin),
            Action::StopSharing {} => {
                let captures = self.capture.active_sessions();
                // The applications are told their sessions stopped; the capture pass then tells
                // the sharing indicator, which goes.
                self.capture.stop_all();
                // Remote control ends with the sharing: who lets go of the screen lets go of the
                // seat.
                let remote = self.remote_stop_all();
                info!(sessions = captures, remote, "stop sharing requested by {origin}");
                let stopped = captures + remote;
                ActionStart::Done(Ok(ActionReply {
                    stopped: Some(u32::try_from(stopped).unwrap_or(u32::MAX)),
                    ..ActionReply::default()
                }))
            }
            Action::StopCapture { session } => {
                if !self.capture.stop_listed_session(*session) {
                    return ActionStart::Done(Err(IpcError::new(
                        ErrorCode::NoSuchSession,
                        format!("no capture session {session}"),
                    )
                    .with_data(json!({ "session": session }))));
                }
                info!(session, "capture session stopped by {origin}");
                ActionStart::Done(Ok(ActionReply {
                    stopped: Some(1),
                    ..ActionReply::default()
                }))
            }

            // Pointer binds only (`precheck` answers them first): pointer binds start their grabs
            // without coming through here.
            Action::MoveWindowInteractive {} | Action::ResizeWindowInteractive {} => {
                ActionStart::Done(Err(pointer_binds_only(action)))
            }

            // The native panel (S2 contract A5): nothing to act on with the panel off.
            Action::Lock {}
            | Action::PanelToggle { .. }
            | Action::Volume { .. }
            | Action::ToggleMute { .. }
            | Action::Media { .. }
            | Action::Brightness { .. }
                if !self.panel.enabled =>
            {
                unsupported("panel")
            }
            Action::PanelToggle { popup, output } => ActionStart::Done(self.panel_toggle_arm(*popup, output, origin)),
            // The lock screen's (S2 CMP.14): a session locked already (by anyone) is fine; a lock
            // skarn-auth could not open is refused (contract A11).
            Action::Lock {} => match self.lock_internal(crate::lock::LockReason::User) {
                crate::lock::LockStart::Locked | crate::lock::LockStart::Already => {
                    ActionStart::Done(Ok(ActionReply::default()))
                }
                crate::lock::LockStart::Refused => unsupported("auth"),
            },
            // The mixer's (S2 CMP.10): the default sink's or source's, through the latest-wins
            // controls; without the helper's audio (no PipeWire, no default) `unsupported`.
            Action::Volume { change, target } => match self.panel_volume_action(*change, *target) {
                Ok(()) => done(),
                Err(_) => unsupported("audio"),
            },
            Action::ToggleMute { target } => match self.panel_mute_action(*target) {
                Ok(()) => done(),
                Err(_) => unsupported("audio"),
            },
            // The control centre's media card (S2 CMP.11): the preferred player, through the
            // helper ([`mpris_command`]); no player: nothing happens, without the helper it is
            // `unsupported`.
            Action::Media { command } => match self.panel_media_action(*command) {
                Ok(()) => done(),
                Err(_) => unsupported("media"),
            },
            // The backlight, through the helper's logind session; a machine without one: nothing.
            Action::Brightness { change } => match self.panel_brightness_action(*change) {
                Ok(()) => done(),
                Err(_) => unsupported("backlight"),
            },
        }
    }

    /// `panel-toggle` with the panel on: refused while the session is locked (the lock screen
    /// holds the outputs), else the popup opens or closes on the output `output` names.
    fn panel_toggle_arm(&mut self, popup: PanelPopupName, output: &OutputRef, origin: &ActionOrigin) -> ActionResult {
        if self.is_locked() {
            return Err(
                IpcError::new(ErrorCode::InputBlocked, "panel-toggle: the session is locked")
                    .with_data(json!({ "reason": "locked" })),
            );
        }
        let name = self.resolve_output_ref(output)?;
        match self.panel_toggle_action(popup, &name) {
            PanelToggle::Toggled => {
                debug!(popup = popup.as_str(), output = name, "panel popup toggled by {origin}");
                Ok(ActionReply {
                    output: Some(name),
                    ..ActionReply::default()
                })
            }
            PanelToggle::NoBar => Err(IpcError::new(
                ErrorCode::NoSuchOutput,
                format!("panel-toggle: {name} has no panel"),
            )
            .with_data(json!({ "output": name }))),
            PanelToggle::NotYet => Err(unsupported_error(&format!("panel-{popup}"))),
        }
    }

    /// Asks the keyboard-focused toplevel to close (`xdg_toplevel.close`); popups and an empty
    /// focus are refused.
    fn close_focused_window(&mut self) -> ActionStart {
        let focus = self.keyboard_focus();
        match focus {
            Some(KeyboardFocusTarget::Window(window)) => {
                info!("closing the focused window");
                self.anim_close_requested(&window);
                crate::window::send_close(&window);
                ActionStart::Done(Ok(self.reply_window(&window)))
            }
            Some(KeyboardFocusTarget::Popup(_)) => {
                trace!("close-window ignored: a popup has the focus");
                no_focused_window("close-window")
            }
            Some(KeyboardFocusTarget::Layer(_) | KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_)) => {
                trace!("close-window ignored: a layer surface or the panel has the focus");
                no_focused_window("close-window")
            }
            None => no_focused_window("close-window"),
        }
    }

    /// Switches to virtual terminal `vt` (the `vt` action and the `Ctrl+Alt+F1..F12` keys).
    pub fn switch_vt(&mut self, vt: i32) {
        self.cancel_chord_capture("VT switch");
        self.release_binds.clear();
        info!(vt, "switching virtual terminal");
        if let Err(err) = self.backend.change_vt(vt) {
            error!(vt, "failed to switch virtual terminal: {err}");
        }
    }
}

/// The window, session, keyboard and capture actions of S1.IPC.6 (02 §9.3).
impl Skarn {
    /// The window an action names by `id`, else the one holding the keyboard focus (a menu's
    /// window for a menu); `what` names the action in the error.
    fn target_window(&self, id: Option<&str>, what: &str) -> Result<Window, IpcError> {
        match id {
            Some(id) => self
                .capture
                .toplevel(id)
                .map(|info| info.window.clone())
                .ok_or_else(|| no_such_window(id)),
            None => self.focused_window().ok_or_else(|| {
                IpcError::new(
                    ErrorCode::NoFocusedWindow,
                    format!("{what}: no window has the keyboard focus"),
                )
            }),
        }
    }

    /// The reply naming `window`, when it is listed.
    fn reply_window(&self, window: &Window) -> ActionReply {
        ActionReply {
            window: self.ipc_window_id(window),
            ..ActionReply::default()
        }
    }

    /// `spawn` with its `cwd` and `env`, answering the child's pid.
    fn spawn_action(&mut self, command: &Command, cwd: Option<&str>, env: &[(&str, &str)]) -> ActionResult {
        let cwd = cwd.map(Path::new);
        if let Some(cwd) = cwd.filter(|cwd| !cwd.is_absolute()) {
            return Err(invalid_params(format!(
                "`cwd` must be an absolute path, not `{}`",
                cwd.display()
            )));
        }
        for (name, value) in env {
            check_env(name, value).map_err(invalid_params)?;
        }
        let pid = self
            .spawn_in(command, cwd, env)
            .map_err(|err| io_error(&format!("cannot start `{command}`"), err))?;
        Ok(ActionReply {
            pid: Some(pid),
            ..ActionReply::default()
        })
    }

    /// `emit-event`: a `custom` event for the subscribers of the `custom` topic, naming the peer
    /// that sent it (nobody for a bind).
    fn emit_event(&mut self, name: &str, data: &Value, origin: &ActionOrigin) -> ActionResult {
        check_event_name(name).map_err(invalid_params)?;
        let size = serde_json::to_vec(data).map(|bytes| bytes.len()).unwrap_or(usize::MAX);
        if size > MAX_EVENT_DATA {
            return Err(IpcError::new(
                ErrorCode::TooLarge,
                format!("`data` is {size} bytes of JSON; at most {MAX_EVENT_DATA} are sent"),
            ));
        }
        let from = match origin {
            ActionOrigin::Ipc { peer, .. } => Some(peer.clone()),
            ActionOrigin::Bind | ActionOrigin::SyntheticBind { .. } => None,
        };
        self.publish_custom_event(Event::Custom {
            name: name.to_owned(),
            data: data.clone(),
            from,
        });
        Ok(ActionReply::default())
    }

    /// Hands a `custom` event to the event stream. The stream and its topics come with S1.IPC.5,
    /// whose publisher takes the event here; until then nobody can subscribe to `custom`, so it
    /// reaches nobody, which is what the action promises.
    fn publish_custom_event(&mut self, event: Event) {
        trace!(?event, "custom event (no subscribers)");
    }

    /// `focus-window`: the window `selector` picks ([`select_window`]) is activated, restored or
    /// shown on the focused output as needed (contract A6); `raise = false` leaves the stack alone,
    /// `warp_pointer` moves the pointer to the middle of the window.
    fn focus_window_action(
        &mut self,
        selector: &Selector<'_>,
        raise: bool,
        warp_pointer: bool,
        origin: &ActionOrigin,
    ) -> ActionResult {
        if selector.is_empty() {
            return Err(invalid_params("`focus-window` needs `id`, `app_id` or `title`"));
        }
        let candidates: Vec<Candidate<Window>> = self
            .capture
            .toplevels()
            .map(|info| Candidate {
                item: info.window.clone(),
                id: info.identifier.to_string(),
                app_id: info.app_id.to_owned(),
                title: info.title.to_owned(),
                focus_seq: win::focus_stamp(info.window),
                created_seq: info.listing_serial,
            })
            .collect();
        let Some(window) = select_window(candidates, selector) else {
            return Err(IpcError::new(ErrorCode::NoSuchWindow, "no window matches")
                .with_data(json!({ "id": selector.id, "app_id": selector.app_id, "title": selector.title })));
        };
        let source = activation_source(origin);
        if raise {
            self.activate_window(&window, source);
        } else {
            self.activate_window_no_raise(&window, source);
        }
        if warp_pointer {
            if let Some(geometry) = self.space.element_geometry(&window) {
                let centre = geometry.loc.to_f64() + geometry.size.to_f64().downscale(2.0).to_point();
                self.warp_pointer(centre);
            }
        }
        Ok(self.reply_window(&window))
    }

    /// `focus-window-direction`: the nearest window that way among the windows the focused output
    /// shows, from the middle of the active window (the pointer without one); see
    /// [`pick_in_direction`].
    fn focus_window_direction(&mut self, direction: Direction, origin: &ActionOrigin) -> ActionResult {
        let shown = self.focused_output_workspaces();
        let active = self.focused_window();
        let centre = |state: &Skarn, window: &Window| {
            state
                .space
                .element_geometry(window)
                .map(|geometry| geometry.loc.to_f64() + geometry.size.to_f64().downscale(2.0).to_point())
        };
        let from = active
            .as_ref()
            .and_then(|window| centre(self, window))
            .unwrap_or_else(|| self.pointer.current_location());
        let candidates: Vec<(Window, Point<f64, Logical>)> = self
            .space
            .elements()
            .filter(|window| Some(*window) != active.as_ref())
            .filter(|window| !win::is_override_redirect(window) && !window.geometry().size.is_empty())
            .filter(|window| {
                shown.is_empty()
                    || self
                        .workspaces
                        .set
                        .workspace_of(window)
                        .is_some_and(|id| shown.contains(&id))
            })
            .filter_map(|window| Some((window.clone(), centre(self, window)?)))
            .collect();
        let Some(window) = pick_in_direction(from, &candidates, direction) else {
            return Err(IpcError::new(
                ErrorCode::NoSuchWindow,
                format!("no window {direction} of the active one"),
            ));
        };
        self.activate_window(&window, activation_source(origin));
        Ok(self.reply_window(&window))
    }

    /// `focus-window-previous`: the listed window focused most recently before the active one
    /// (an Alt-Tab toggle).
    fn focus_window_previous(&mut self, origin: &ActionOrigin) -> ActionResult {
        let active = self.ipc.active.get().cloned();
        let window = self
            .capture
            .toplevels()
            .map(|info| info.window)
            .filter(|window| Some(*window) != active.as_ref() && window.alive())
            .map(|window| (win::focus_stamp(window), window))
            .filter(|(stamp, _)| *stamp > 0)
            .max_by_key(|(stamp, _)| *stamp)
            .map(|(_, window)| window.clone());
        let Some(window) = window else {
            return Err(IpcError::new(
                ErrorCode::NoSuchWindow,
                "no window was focused before the active one",
            ));
        };
        self.activate_window(&window, activation_source(origin));
        Ok(self.reply_window(&window))
    }

    /// `minimize-window`: `on` minimizes a window on screen, `off` restores a minimized one (and
    /// shows its workspace, focusing it); `toggle` does whichever applies.
    fn minimize_window_action(&mut self, state: Toggle, id: Option<&str>, origin: &ActionOrigin) -> ActionResult {
        let window = self.target_window(id, "minimize-window")?;
        let minimized = self.is_minimized(&window);
        match (minimized, state.apply(minimized)) {
            (false, true) => self.minimize_window(&window),
            (true, false) => self.activate_window(&window, activation_source(origin)),
            _ => {}
        }
        Ok(self.reply_window(&window))
    }

    /// `restore-window` with an `id`: a minimized window comes back and is focused; any other
    /// window is left as it is.
    fn restore_window_action(&mut self, id: &str, origin: &ActionOrigin) -> ActionResult {
        let window = self.target_window(Some(id), "restore-window")?;
        if self.is_minimized(&window) {
            self.activate_window(&window, activation_source(origin));
        }
        Ok(self.reply_window(&window))
    }

    /// `move-window`: the client area's top-left corner goes to `to`, or moves by it.
    fn move_window_action(&mut self, id: Option<&str>, to: Point<i32, Logical>, relative: bool) -> ActionResult {
        let window = self.target_window(id, "move-window")?;
        if win::is_fullscreen(&window) {
            return Err(fullscreen_refused("move-window"));
        }
        let current = self.window_location(&window).unwrap_or_default();
        self.place_window(&window, Some(moved_location(current, to, relative)), None);
        Ok(self.reply_window(&window))
    }

    /// `resize-window`: a new client size, each side absolute, relative or a percentage of the
    /// work area, kept within the client's limits; the top-left corner stays.
    fn resize_window_action(&mut self, id: Option<&str>, width: Dimension, height: Dimension) -> ActionResult {
        let window = self.target_window(id, "resize-window")?;
        if win::is_fullscreen(&window) {
            return Err(fullscreen_refused("resize-window"));
        }
        let current = window.geometry().size;
        let area = self.window_work_area(&window).map(|area| area.size).unwrap_or(current);
        // A relative length may go below zero: the sides are clamped before they make a size.
        let size = (
            resolve_dimension(width, current.w, area.w),
            resolve_dimension(height, current.h, area.h),
        );
        let (min, max) = win::size_limits(&window);
        self.place_window(&window, None, Some(clamp_size(size, min, max)));
        Ok(self.reply_window(&window))
    }

    /// `set-window-geometry`: move and resize in one configure.
    fn set_window_geometry_action(
        &mut self,
        id: Option<&str>,
        location: Point<i32, Logical>,
        size: (i32, i32),
    ) -> ActionResult {
        if size.0 <= 0 || size.1 <= 0 {
            return Err(invalid_params(format!(
                "`width` and `height` must be positive, not {}×{}",
                size.0, size.1
            )));
        }
        let window = self.target_window(id, "set-window-geometry")?;
        if win::is_fullscreen(&window) {
            return Err(fullscreen_refused("set-window-geometry"));
        }
        let (min, max) = win::size_limits(&window);
        self.place_window(&window, Some(location), Some(clamp_size(size, min, max)));
        Ok(self.reply_window(&window))
    }

    /// `centre-window`: its frame centred in its output's work area.
    fn centre_window_action(&mut self, id: Option<&str>) -> ActionResult {
        let window = self.target_window(id, "centre-window")?;
        if win::is_fullscreen(&window) {
            return Err(fullscreen_refused("centre-window"));
        }
        self.centre_window_on_request(&window);
        Ok(self.reply_window(&window))
    }

    /// `fullscreen-window`: on, on `output` (its own by default; a window made fullscreen on
    /// another output first joins the active workspace there, since fullscreen is per workspace),
    /// or off. The reply names the output it is fullscreen on.
    fn fullscreen_window_action(
        &mut self,
        state: Toggle,
        id: Option<&str>,
        output: Option<&OutputRef>,
        origin: &ActionOrigin,
    ) -> ActionResult {
        let window = self.target_window(id, "fullscreen-window")?;
        let fullscreen = win::is_fullscreen(&window);
        let had_focus = self.focused_window().as_ref() == Some(&window);
        let target = output.map(|output| self.resolve_output_ref(output)).transpose()?;
        if !state.apply(fullscreen) {
            self.unfullscreen_window(&window);
            return Ok(self.reply_window(&window));
        }
        let own = self.window_workspace_output(&window).map(|output| output.name());
        let elsewhere = target
            .as_ref()
            .filter(|target| own.is_some() && own.as_ref() != Some(*target));
        if let Some(name) = elsewhere {
            let active = self
                .workspaces
                .set
                .slot(name)
                .map(|slot| slot.active)
                .ok_or_else(|| workspace_error(crate::workspace::model::WorkspaceError::NoSuchOutput))?;
            if fullscreen {
                self.unfullscreen_window(&window);
            }
            self.move_window_to_workspace(&window, &WorkspaceTarget::Id(active), false)
                .map_err(workspace_error)?;
        }
        if !fullscreen || elsewhere.is_some() {
            let output = target.as_deref().and_then(|name| self.output_named(name));
            self.fullscreen_window_on(&window, output, None);
        }
        if had_focus && elsewhere.is_some() {
            // Leaving its workspace took the keyboard from it; the output it went to takes it.
            self.activate_window(&window, activation_source(origin));
        }
        let mut reply = self.reply_window(&window);
        reply.output = self
            .window_workspace_output(&window)
            .or_else(|| self.space.outputs_for_element(&window).into_iter().next())
            .map(|output| output.name());
        Ok(reply)
    }

    /// `tag-window`: adds or removes a tag (at most 64 bytes, 32 per window).
    fn tag_window_action(&mut self, tag: &str, state: Toggle, id: Option<&str>) -> ActionResult {
        if tag.is_empty() || tag.len() > MAX_TAG {
            return Err(invalid_params(format!("a tag is 1 to {MAX_TAG} bytes")));
        }
        let window = self.target_window(id, "tag-window")?;
        let data = IpcWindowData::of(&window);
        let tags = data.tags();
        let tagged = tags.iter().any(|existing| existing == tag);
        let on = state.apply(tagged);
        if on && !tagged && tags.len() >= MAX_TAGS {
            return Err(invalid_params(format!("a window carries at most {MAX_TAGS} tags")));
        }
        if data.set_tag(tag, on) {
            // Tags are the IPC's own: no flag of the hook's names them, but the window changed.
            self.on_window_changed(&window, WindowChange::empty());
            // A rule may match on the tag.
            self.effects_tags_changed(&window);
        }
        Ok(self.reply_window(&window))
    }

    /// `set-window-opacity`: overrides (or, `reset`, stops overriding) the opacity of a window over
    /// its rules (EFX contract §8.1). The effects' own function checks the range; the IPC reports
    /// it as `invalid-params` like any argument.
    fn set_window_opacity_action(&mut self, opacity: OpacityArg, id: Option<&str>) -> ActionResult {
        let window = self.target_window(id, "set-window-opacity")?;
        let opacity = match opacity {
            OpacityArg::Set(opacity) => Some(opacity as f32),
            OpacityArg::Reset => None,
        };
        self.set_window_opacity(&window, opacity).map_err(invalid_params)?;
        Ok(self.reply_window(&window))
    }

    /// `set-window-blur`: overrides the blur setting of a window over its rules (EFX contract §8.1).
    fn set_window_blur_action(&mut self, state: BlurState, id: Option<&str>) -> ActionResult {
        let window = self.target_window(id, "set-window-blur")?;
        let request = match state {
            BlurState::On => BlurRequest::On,
            BlurState::Off => BlurRequest::Off,
            BlurState::Client => BlurRequest::Client,
            BlurState::Toggle => BlurRequest::Toggle,
            BlurState::Reset => BlurRequest::Reset,
        };
        self.set_window_blur(&window, request);
        Ok(self.reply_window(&window))
    }

    /// `switch-keyboard-layout`: the xkb group of the seat's keymap ([`resolve_layout`]); the
    /// focused client is told the new group with its modifiers.
    fn switch_keyboard_layout(&mut self, layout: &LayoutRef) -> ActionResult {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return Err(IpcError::new(ErrorCode::Unsupported, "the seat has no keyboard")
                .with_data(json!({ "feature": "keyboard" })));
        };
        let shorts: Vec<String> = self
            .keyboard_settings
            .layout
            .split(',')
            .map(|short| short.trim().to_owned())
            .collect();
        let (names, current) = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let names: Vec<String> = xkb.layouts().map(|layout| xkb.layout_name(layout).to_owned()).collect();
            (names, xkb.active_layout().0)
        });
        let index = resolve_layout(layout, current, &names, &shorts).map_err(invalid_params)?;
        keyboard.with_xkb_state(self, |mut context| context.set_layout(Layout(index)));
        debug!(layout = index, name = names[index as usize], "keyboard layout switched");
        Ok(ActionReply {
            layout: Some(index),
            ..ActionReply::default()
        })
    }

    /// `kill-window`: `signal` to the process behind `window`. A Wayland client is signalled
    /// through the pidfd taken when it connected, so a pid reused after it exited is never hit.
    /// An X11 window's client is the X-Resource pid the X11 helper reported; before it has, the
    /// helper is asked and the action answers later, falling back for `kill` to `XKillClient`,
    /// which ends the client's connection to the X server.
    fn kill_window(&mut self, window: &Window, signal: Signal, ctx: &ActionContext) -> ActionStart {
        let id = self.ipc_window_id(window);
        let origin = &ctx.origin;
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                let result = toplevel
                    .wl_surface()
                    .client()
                    .ok_or_else(|| no_pid("the window's client is gone"))
                    .and_then(|client| {
                        let state = client
                            .get_data::<ClientState>()
                            .ok_or_else(|| no_pid("the window's client has no state"))?;
                        let (Some(pid), Some(pidfd)) = (state.pid, state.pidfd.as_ref()) else {
                            return Err(no_pid("the window's client has no pid Skarn can signal"));
                        };
                        if pid == std::process::id() {
                            return Err(no_pid("the window is Skarn's own"));
                        }
                        info!(pid, %signal, "signalling a window's client, requested by {origin}");
                        rustix::process::pidfd_send_signal(pidfd, rustix_signal(signal))
                            .map_err(|err| io_error("cannot signal the window's client", err))?;
                        Ok(pid)
                    });
                ActionStart::Done(result.map(|pid| kill_reply(id, Some(pid))))
            }
            WindowSurface::X11(_) => {
                if let (Some(pid), _) = IpcWindowData::of(window).x11_pid() {
                    info!(pid, %signal, "signalling an X11 window's client, requested by {origin}");
                    return ActionStart::Done(signal_pid(pid, signal).map(|()| kill_reply(id, Some(pid))));
                }
                let Some(xid) = win::x11_window_id(window) else {
                    return ActionStart::Done(Err(no_pid("the X11 window has no id")));
                };
                let job = match origin {
                    ActionOrigin::Ipc { conn, .. } => Some(self.ipc.new_job(*conn)),
                    ActionOrigin::Bind | ActionOrigin::SyntheticBind { .. } => None,
                };
                let asked = self.x11_client_pid(xid, move |state, pid| match pid {
                    Some(pid) => {
                        info!(pid, %signal, "signalling an X11 window's client");
                        let result = signal_pid(pid, signal).map(|()| kill_reply(id, Some(pid)));
                        finish_job(state, job, result);
                    }
                    None if signal == Signal::Kill => {
                        info!(
                            xid,
                            "killing an X11 window's client with XKillClient: the X server knows no pid"
                        );
                        let asked = state.x11_kill_client(xid, move |state, accepted| {
                            let result = if accepted {
                                Ok(kill_reply(id, None))
                            } else {
                                Err(IpcError::new(ErrorCode::IoError, "the X server refused XKillClient"))
                            };
                            finish_job(state, job, result);
                        });
                        if !asked {
                            finish_job(state, job, Err(no_pid("the X11 helper stopped")));
                        }
                    }
                    None => finish_job(
                        state,
                        job,
                        Err(no_pid("the X server knows no pid for the window's client")),
                    ),
                });
                if !asked {
                    finish_job(self, job, Err(no_pid("the X11 helper is not running")));
                }
                match job {
                    Some(job) => ActionStart::Pending(job),
                    // A bind does not wait: the outcome is logged.
                    None => done(),
                }
            }
        }
    }
}

/// Answers the job of an asynchronous action, or, for a bind (no job), logs a failure.
fn finish_job(state: &mut Skarn, job: Option<JobId>, result: ActionResult) {
    match job {
        Some(job) => state.ipc.complete(job, result),
        None => {
            if let Err(err) = result {
                debug!("bind action failed: {err}");
            }
        }
    }
}

/// `kill-window`'s reply.
fn kill_reply(window: Option<String>, pid: Option<u32>) -> ActionReply {
    ActionReply {
        window,
        pid,
        ..ActionReply::default()
    }
}

/// The signal `signal` names.
fn rustix_signal(signal: Signal) -> rustix::process::Signal {
    use rustix::process::Signal as S;
    match signal {
        Signal::Kill => S::KILL,
        Signal::Term => S::TERM,
        Signal::Int => S::INT,
        Signal::Hup => S::HUP,
        Signal::Quit => S::QUIT,
        Signal::Stop => S::STOP,
        Signal::Cont => S::CONT,
        Signal::Usr1 => S::USR1,
        Signal::Usr2 => S::USR2,
    }
}

/// Sends `signal` to process `pid` through a pidfd opened now, never to Skarn itself.
fn signal_pid(pid: u32, signal: Signal) -> Result<(), IpcError> {
    if pid == std::process::id() {
        return Err(no_pid("the window is Skarn's own"));
    }
    let raw = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw);
    let pid = raw.ok_or_else(|| no_pid(format!("{pid} is not a process id")))?;
    let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
        .map_err(|err| io_error("cannot open the window's process", err))?;
    rustix::process::pidfd_send_signal(&pidfd, rustix_signal(signal))
        .map_err(|err| io_error("cannot signal the window's process", err))
}

/// An `emit-event` name: 1 to 64 bytes of `[a-z0-9._-]`.
fn check_event_name(name: &str) -> Result<(), String> {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-');
    if name.is_empty() || name.len() > MAX_EVENT_NAME || !name.bytes().all(allowed) {
        return Err(format!(
            "an event name is 1 to {MAX_EVENT_NAME} bytes of a-z, 0-9, `.`, `_` and `-`, not `{name}`"
        ));
    }
    Ok(())
}

/// A variable `spawn`'s `env` sets: a non-empty name without `=` or NUL, a value without NUL.
fn check_env(name: &str, value: &str) -> Result<(), String> {
    if name.is_empty() || name.contains(['=', '\0']) {
        return Err(format!("`{name}` is not an environment variable name"));
    }
    if value.contains('\0') {
        return Err(format!("the value of `{name}` holds a NUL byte"));
    }
    Ok(())
}

/// Which windows `focus-window` may pick: every given selector must match.
#[derive(Clone, Copy, Debug, Default)]
struct Selector<'a> {
    /// The exact id.
    id: Option<&'a str>,
    /// The exact app id.
    app_id: Option<&'a str>,
    /// A substring of the title, ignoring case.
    title: Option<&'a str>,
}

impl Selector<'_> {
    fn is_empty(&self) -> bool {
        self.id.is_none() && self.app_id.is_none() && self.title.is_none()
    }

    fn matches<T>(&self, candidate: &Candidate<T>) -> bool {
        self.id.map_or(true, |id| id == candidate.id)
            && self.app_id.map_or(true, |app_id| app_id == candidate.app_id)
            && self.title.map_or(true, |title| {
                candidate.title.to_lowercase().contains(&title.to_lowercase())
            })
    }
}

/// A listed window, as `focus-window` compares it.
#[derive(Clone, Debug)]
struct Candidate<T> {
    item: T,
    id: String,
    app_id: String,
    title: String,
    focus_seq: u64,
    created_seq: u64,
}

/// The window `selector` picks among `candidates`: of those that match, the most recently
/// focused, then the most recently listed (02 §9.3).
fn select_window<T>(candidates: Vec<Candidate<T>>, selector: &Selector<'_>) -> Option<T> {
    candidates
        .into_iter()
        .filter(|candidate| selector.matches(candidate))
        .max_by_key(|candidate| (candidate.focus_seq, candidate.created_seq))
        .map(|candidate| candidate.item)
}

/// The window `focus-window-direction` goes to from `from` (02 §9.3): of the `candidates`
/// (windows with their centres, bottom of the stack first), those whose centre lies that way
/// (a positive distance along the direction), scored by the distance along it plus twice the
/// distance across it; the lowest score wins, a tie going to the window higher in the stack.
fn pick_in_direction<T: Clone>(
    from: Point<f64, Logical>,
    candidates: &[(T, Point<f64, Logical>)],
    direction: Direction,
) -> Option<T> {
    let (ux, uy) = match direction {
        Direction::Left => (-1.0, 0.0),
        Direction::Right => (1.0, 0.0),
        Direction::Up => (0.0, -1.0),
        Direction::Down => (0.0, 1.0),
    };
    let mut best: Option<(f64, &T)> = None;
    for (item, centre) in candidates {
        let (dx, dy) = (centre.x - from.x, centre.y - from.y);
        let along = dx * ux + dy * uy;
        if along <= 0.0 {
            continue;
        }
        let across = dx * uy - dy * ux;
        let score = along.abs() + 2.0 * across.abs();
        // `<=`: later candidates are higher in the stack and win ties.
        if best.map_or(true, |(best, _)| score <= best) {
            best = Some((score, item));
        }
    }
    best.map(|(_, item)| item.clone())
}

/// Where `move-window` puts a client area now at `current`: at `to`, or moved by it.
fn moved_location(current: Point<i32, Logical>, to: Point<i32, Logical>, relative: bool) -> Point<i32, Logical> {
    if relative {
        Point::from((current.x.saturating_add(to.x), current.y.saturating_add(to.y)))
    } else {
        to
    }
}

/// One side of `resize-window`'s new size: absolute, relative to the `current` side, or a
/// percentage of the work area's side `area`.
fn resolve_dimension(dimension: Dimension, current: i32, area: i32) -> i32 {
    match dimension {
        Dimension::Absolute(length) => length,
        Dimension::Relative(delta) => current.saturating_add(delta),
        Dimension::Percent(percent) => (f64::from(area) * percent / 100.0).round() as i32,
    }
}

/// The client size `(width, height)` asks for, kept within the client's limits (`0` in a limit:
/// none on that side) and at least one pixel. The sides come as plain numbers: a relative length
/// may have gone below zero, which a `Size` cannot hold.
fn clamp_size(size: (i32, i32), min: Size<i32, Logical>, max: Size<i32, Logical>) -> Size<i32, Logical> {
    let side = |length: i32, min: i32, max: i32| {
        let length = if max > 0 { length.min(max) } else { length };
        length.max(min).max(1)
    };
    Size::from((side(size.0, min.w, max.w), side(size.1, min.h, max.h)))
}

/// The xkb group `layout` names in a keymap with the layouts `names` (xkb's full names, such as
/// "Swedish"), `shorts` (the configured short names, such as "se", in the same order) and group
/// `current` active: `next` and `prev` wrap, an index must exist, a name matches a full name
/// ignoring case or a short name exactly.
fn resolve_layout(layout: &LayoutRef, current: u32, names: &[String], shorts: &[String]) -> Result<u32, String> {
    let count = u32::try_from(names.len()).unwrap_or(u32::MAX);
    if count == 0 {
        return Err("the keymap has no layouts".into());
    }
    match layout {
        LayoutRef::Next => Ok((current + 1) % count),
        LayoutRef::Prev => Ok((current + count - 1) % count),
        LayoutRef::Index(index) if *index < count => Ok(*index),
        LayoutRef::Index(index) => Err(format!("there is no layout {index}: the keymap has {count}")),
        LayoutRef::Name(name) => names
            .iter()
            .position(|full| full.eq_ignore_ascii_case(name))
            .or_else(|| shorts.iter().take(names.len()).position(|short| short == name))
            .map(|index| index as u32)
            .ok_or_else(|| format!("no layout `{name}` (the keymap has: {})", names.join(", "))),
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

    #[test]
    fn the_actions_of_this_package_need_their_classes() {
        // 00 §1.4's class column for the actions whose semantics live here.
        for (action, class) in [
            ("reload-config", Class::Exec),
            (r#"{"spawn":"kitty"}"#, Class::Exec),
            (r#"{"emit-event":"bar.reload"}"#, Class::Window),
            (r#"{"focus-window":"1"}"#, Class::Window),
            (r#"{"focus-window-direction":"left"}"#, Class::Window),
            ("focus-window-previous", Class::Window),
            ("close-window", Class::Window),
            ("kill-window", Class::Window),
            (r#"{"move-window":{"x":0,"y":0}}"#, Class::Window),
            (r#"{"resize-window":{"width":800,"height":"50%"}}"#, Class::Window),
            (
                r#"{"set-window-geometry":{"x":0,"y":0,"width":1,"height":1}}"#,
                Class::Window,
            ),
            ("centre-window", Class::Window),
            ("center-window", Class::Window),
            ("maximize-window", Class::Window),
            ("fullscreen-window", Class::Window),
            ("minimize-window", Class::Window),
            ("restore-window", Class::Window),
            ("raise-window", Class::Window),
            ("lower-window", Class::Window),
            ("set-window-urgent", Class::Window),
            (r#"{"tag-window":"work"}"#, Class::Window),
            (r#"{"set-window-opacity":0.8}"#, Class::Window),
            (r#"{"set-window-blur":"toggle"}"#, Class::Window),
            ("set-window-no-screencast", Class::Capture),
            ("set-window-always-on-top", Class::Window),
            ("set-window-pinned", Class::Window),
            (r#"{"switch-keyboard-layout":"next"}"#, Class::Window),
            (r#"{"stop-capture":3}"#, Class::Capture),
        ] {
            let action: Action = action.parse().unwrap_or_else(|err| panic!("{action}: {err}"));
            assert_eq!(action.class(), class, "{action}");
            let err = precheck(&action, &ipc(&[Class::Read])).unwrap_err();
            assert_eq!(err.code, ErrorCode::PermissionDenied, "{action}");
            assert_eq!(precheck(&action, &ipc(&[class])), Ok(()), "{action}");
        }
    }

    #[test]
    fn the_panels_actions_need_their_classes() {
        // S2's 00 §1.4 rows.
        for (action, class) in [
            ("lock", Class::Session),
            (r#"{"panel-toggle":"launcher"}"#, Class::Window),
            (r#"{"volume":"+5"}"#, Class::Window),
            ("toggle-mute", Class::Window),
            (r#"{"media":"next"}"#, Class::Window),
        ] {
            let action: Action = action.parse().unwrap();
            assert_eq!(action.class(), class, "{action}");
            assert!(action.bindable() && !action.pointer_only(), "{action}");
            let err = precheck(&action, &ipc(&[Class::Read])).unwrap_err();
            assert_eq!(err.code, ErrorCode::PermissionDenied, "{action}");
            assert_eq!(precheck(&action, &ipc(&[class])), Ok(()), "{action}");
        }
    }

    #[test]
    fn media_stop_pauses() {
        assert_eq!(mpris_command(MediaCommand::PlayPause), MprisCmd::PlayPause);
        assert_eq!(mpris_command(MediaCommand::Next), MprisCmd::Next);
        assert_eq!(mpris_command(MediaCommand::Previous), MprisCmd::Previous);
        assert_eq!(mpris_command(MediaCommand::Stop), MprisCmd::Pause);
    }

    fn at(x: f64, y: f64) -> Point<f64, Logical> {
        Point::from((x, y))
    }

    /// The centre of a window at `(x, y)` sized `w × h`.
    fn centre(x: f64, y: f64, w: f64, h: f64) -> Point<f64, Logical> {
        at(x + w / 2.0, y + h / 2.0)
    }

    #[test]
    fn direction_focus_takes_the_nearest_window_that_way() {
        // The active window's centre is (500, 500); four windows around it (bottom → top).
        let from = centre(400.0, 400.0, 200.0, 200.0);
        let windows = [
            ("left", centre(0.0, 400.0, 200.0, 200.0)),
            ("right", centre(800.0, 400.0, 200.0, 200.0)),
            ("up", centre(400.0, 0.0, 200.0, 200.0)),
            ("down", centre(400.0, 800.0, 200.0, 200.0)),
        ];
        assert_eq!(pick_in_direction(from, &windows, Direction::Left), Some("left"));
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), Some("right"));
        assert_eq!(pick_in_direction(from, &windows, Direction::Up), Some("up"));
        assert_eq!(pick_in_direction(from, &windows, Direction::Down), Some("down"));
    }

    #[test]
    fn direction_focus_weighs_the_distance_across_twice() {
        let from = at(0.0, 0.0);
        // 300 along and 0 across (score 300) beats 100 along and 150 across (score 400)…
        let windows = [("near-but-off", at(100.0, 150.0)), ("far-in-line", at(300.0, 0.0))];
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), Some("far-in-line"));
        // …and 100 along, 50 across (score 200) beats both.
        let windows = [
            ("near-but-off", at(100.0, 150.0)),
            ("far-in-line", at(300.0, 0.0)),
            ("close", at(100.0, -50.0)),
        ];
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), Some("close"));
    }

    #[test]
    fn direction_focus_ties_go_up_the_stack_and_nothing_that_way_is_none() {
        let from = at(0.0, 0.0);
        // Mirror images across the axis score the same: the later one (higher) wins.
        let windows = [("below", at(200.0, 50.0)), ("above", at(200.0, -50.0))];
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), Some("above"));
        let windows = [("above", at(200.0, -50.0)), ("below", at(200.0, 50.0))];
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), Some("below"));
        // A centre level with the origin, or behind it, is not that way.
        let windows = [("level", at(0.0, 300.0)), ("behind", at(-10.0, 0.0))];
        assert_eq!(pick_in_direction(from, &windows, Direction::Right), None);
        assert_eq!(pick_in_direction(from, &windows, Direction::Down), Some("level"));
        assert_eq!(pick_in_direction::<&str>(from, &[], Direction::Up), None);
    }

    fn candidate(
        item: &'static str,
        app_id: &str,
        title: &str,
        focus_seq: u64,
        created_seq: u64,
    ) -> Candidate<&'static str> {
        Candidate {
            item,
            id: item.to_owned(),
            app_id: app_id.to_owned(),
            title: title.to_owned(),
            focus_seq,
            created_seq,
        }
    }

    fn windows() -> Vec<Candidate<&'static str>> {
        vec![
            candidate("a", "firefox", "Mozilla Firefox", 5, 1),
            candidate("b", "firefox", "Private Browsing — Mozilla Firefox", 9, 2),
            candidate("c", "kitty", "~/src", 0, 3),
            candidate("d", "kitty", "vim", 0, 4),
        ]
    }

    #[test]
    fn focus_window_selectors_all_match_and_the_most_recent_wins() {
        let select = |id, app_id, title| select_window(windows(), &Selector { id, app_id, title });
        assert_eq!(select(Some("c"), None, None), Some("c"));
        assert_eq!(select(Some("nope"), None, None), None);
        // Several matches: the highest focus_seq…
        assert_eq!(select(None, Some("firefox"), None), Some("b"));
        // …then, never focused, the highest created_seq.
        assert_eq!(select(None, Some("kitty"), None), Some("d"));
        // The title is a case-insensitive substring; every selector given must match.
        assert_eq!(select(None, None, Some("mozilla firefox")), Some("b"));
        assert_eq!(select(None, None, Some("VIM")), Some("d"));
        assert_eq!(select(Some("a"), Some("firefox"), Some("mozilla")), Some("a"));
        assert_eq!(select(Some("a"), Some("kitty"), None), None);
        // The app id is exact.
        assert_eq!(select(None, Some("fire"), None), None);
        assert!(Selector::default().is_empty());
    }

    #[test]
    fn move_arithmetic_is_absolute_or_relative() {
        let current = Point::from((100, 200));
        assert_eq!(
            moved_location(current, Point::from((10, -20)), false),
            Point::from((10, -20))
        );
        assert_eq!(
            moved_location(current, Point::from((10, -20)), true),
            Point::from((110, 180))
        );
        let far = Point::from((i32::MAX, i32::MIN));
        assert_eq!(
            moved_location(current, far, true),
            Point::from((i32::MAX, i32::MIN + 200))
        );
    }

    #[test]
    fn resize_lengths_resolve_against_the_window_and_the_work_area() {
        assert_eq!(resolve_dimension(Dimension::Absolute(800), 640, 2560), 800);
        assert_eq!(resolve_dimension(Dimension::Relative(50), 640, 2560), 690);
        assert_eq!(resolve_dimension(Dimension::Relative(-50), 640, 2560), 590);
        assert_eq!(resolve_dimension(Dimension::Percent(50.0), 640, 2560), 1280);
        assert_eq!(resolve_dimension(Dimension::Percent(33.3), 640, 1000), 333);
        assert_eq!(resolve_dimension("+50".parse().unwrap(), 100, 0), 150);
    }

    #[test]
    fn sizes_are_kept_within_the_client_limits() {
        let size = |w, h| Size::<i32, Logical>::from((w, h));
        let none = size(0, 0);
        assert_eq!(clamp_size((800, 600), none, none), size(800, 600));
        // At least one pixel, however far a relative length went.
        assert_eq!(clamp_size((-40, 0), none, none), size(1, 1));
        // The minimum and maximum the client set, per side; 0 is no limit on that side.
        assert_eq!(clamp_size((100, 5000), size(200, 150), size(0, 1200)), size(200, 1200));
        assert_eq!(clamp_size((900, 700), size(300, 200), size(640, 480)), size(640, 480));
        // A fixed-size dialog stays its size.
        assert_eq!(clamp_size((10, 10), size(400, 300), size(400, 300)), size(400, 300));
    }

    #[test]
    fn layouts_resolve_by_step_index_and_name() {
        let names: Vec<String> = ["English (US)", "Swedish"].map(String::from).to_vec();
        let shorts: Vec<String> = ["us", "se"].map(String::from).to_vec();
        let resolve = |layout: &str, current| resolve_layout(&layout.parse().unwrap(), current, &names, &shorts);
        assert_eq!(resolve("next", 0), Ok(1));
        assert_eq!(resolve("next", 1), Ok(0));
        assert_eq!(resolve("prev", 0), Ok(1));
        assert_eq!(resolve("1", 0), Ok(1));
        assert!(resolve("2", 0).is_err());
        assert_eq!(resolve("se", 0), Ok(1));
        assert_eq!(resolve("swedish", 0), Ok(1));
        assert_eq!(resolve("English (US)", 1), Ok(0));
        assert!(resolve("de", 0).unwrap_err().contains("Swedish"));
        assert!(resolve_layout(&LayoutRef::Next, 0, &[], &[]).is_err());
    }

    #[test]
    fn event_names_and_spawn_variables_are_checked() {
        for good in ["a", "bar.reload", "my-shell_2.x", &"x".repeat(64)] {
            assert_eq!(check_event_name(good), Ok(()), "{good}");
        }
        for bad in ["", "Bar", "with space", "ünï", "a/b", &"x".repeat(65)] {
            assert!(check_event_name(bad).is_err(), "{bad}");
        }
        assert_eq!(check_env("QT_QPA_PLATFORMTHEME", "qt6ct"), Ok(()));
        assert_eq!(check_env("EMPTY", ""), Ok(()));
        assert!(check_env("", "x").is_err());
        assert!(check_env("A=B", "x").is_err());
        assert!(check_env("A\0", "x").is_err());
        assert!(check_env("A", "x\0y").is_err());
    }

    #[test]
    fn skarn_never_signals_itself() {
        let err = signal_pid(std::process::id(), Signal::Kill).unwrap_err();
        assert_eq!(err.code, ErrorCode::NoPid);
        assert_eq!(signal_pid(0, Signal::Term).unwrap_err().code, ErrorCode::NoPid);
        assert_eq!(rustix_signal(Signal::Kill), rustix::process::Signal::KILL);
        assert_eq!(rustix_signal(Signal::Usr2), rustix::process::Signal::USR2);
    }

    #[test]
    fn a_child_is_signalled_through_its_pidfd() {
        let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        signal_pid(child.id(), Signal::Term).unwrap();
        let status = child.wait().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(15));
    }
}

/// The actions on a whole compositor ([`crate::input::seat_tests`]'s harness: a real [`Skarn`]
/// without devices, wayland-client windows over socket pairs), run as a bind runs them. On a
/// machine without a DRM render node the tests print why and pass.
#[cfg(test)]
mod seat_tests {
    use skarn_ipc::model::BlurSource;
    use smithay::{reexports::wayland_server::Resource, wayland::seat::WaylandFocus};

    use super::*;
    use crate::input::seat_tests::{App, Harness, Toplevel};

    /// Runs `action` (its JSON form) as a key binding does: its reply, or its error code.
    fn run(harness: &mut Harness, action: &str) -> Result<ActionReply, String> {
        let action: Action = action.parse().expect("a valid action");
        match harness.state.run_action(&action, &ActionContext::bind()) {
            ActionStart::Done(result) => result.map_err(|err| err.code.as_str().to_owned()),
            ActionStart::Pending(_) => panic!("a bind's action does not wait"),
        }
    }

    /// Opens a 300 × 200 window of `app` and returns it once the compositor has placed it.
    fn open(harness: &mut Harness, app: &mut App) -> Window {
        open_toplevel(harness, app).0
    }

    /// [`open`], with the client's side of the window. The window is listed (the capture pass
    /// lists it, as a loop turn does), so it has an id.
    fn open_toplevel(harness: &mut Harness, app: &mut App) -> (Window, Toplevel) {
        let toplevel = app.window(harness, 300, 200);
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
        (window, toplevel)
    }

    /// The client acknowledges what the compositor configured and commits, which makes the
    /// configured state (maximized, …) the window's current one.
    fn ack_and_commit(harness: &mut Harness, app: &mut App, toplevel: &Toplevel) {
        app.sync(harness);
        toplevel.surface.commit();
        app.sync(harness);
    }

    fn id(harness: &Harness, window: &Window) -> String {
        harness.state.ipc_window_id(window).expect("the window is listed")
    }

    fn one_output() -> Option<Harness> {
        let mut harness = Harness::new()?;
        harness.add_output("A", (1920, 1080), (0, 0));
        Some(harness)
    }

    /// The client size the compositor asked `window` for last.
    fn asked_size(window: &Window) -> Option<Size<i32, Logical>> {
        window
            .toplevel()
            .expect("an xdg toplevel")
            .with_pending_state(|state| state.size)
    }

    fn stack(state: &Skarn) -> Vec<Window> {
        state.space.elements().cloned().collect()
    }

    #[test]
    fn move_resize_and_centre_place_the_client_area() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let window = open(&mut harness, &mut app);
        let at = |harness: &Harness| harness.state.space.element_location(&window);

        assert!(run(&mut harness, r#"{"move-window":{"x":100,"y":50}}"#).is_ok());
        assert_eq!(at(&harness), Some(Point::from((100, 50))));
        assert!(run(&mut harness, r#"{"move-window":{"x":10,"y":-10,"relative":true}}"#).is_ok());
        assert_eq!(at(&harness), Some(Point::from((110, 40))));

        // Half the work area wide, 100 taller; the top-left corner stays.
        assert!(run(&mut harness, r#"{"resize-window":{"width":"50%","height":"+100"}}"#).is_ok());
        assert_eq!(asked_size(&window), Some(Size::from((960, 300))));
        assert_eq!(at(&harness), Some(Point::from((110, 40))));
        // However far a relative length goes, at least a pixel is asked for.
        assert!(run(&mut harness, r#"{"resize-window":{"width":"-5000","height":10}}"#).is_ok());
        assert_eq!(asked_size(&window), Some(Size::from((1, 10))));

        assert!(run(
            &mut harness,
            r#"{"set-window-geometry":{"x":5,"y":6,"width":640,"height":480}}"#
        )
        .is_ok());
        assert_eq!(at(&harness), Some(Point::from((5, 6))));
        assert_eq!(asked_size(&window), Some(Size::from((640, 480))));
        assert_eq!(
            run(
                &mut harness,
                r#"{"set-window-geometry":{"x":0,"y":0,"width":0,"height":480}}"#
            )
            .unwrap_err(),
            "invalid-params"
        );

        // Centred at the size it has drawn (the test client keeps its 300 × 200 buffer).
        assert!(run(&mut harness, "centre-window").is_ok());
        let (frame, offset) = harness.state.frame_size_and_offset(&window);
        let corner = Point::from(((1920 - frame.w) / 2, (1080 - frame.h) / 2));
        assert_eq!(at(&harness), Some(corner + offset));
    }

    #[test]
    fn a_maximized_window_that_moves_is_unmaximized_where_it_is() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let (window, toplevel) = open_toplevel(&mut harness, &mut app);
        assert!(run(&mut harness, r#"{"maximize-window":"on"}"#).is_ok());
        ack_and_commit(&mut harness, &mut app, &toplevel);
        assert!(win::is_maximized(&window));
        assert!(run(&mut harness, r#"{"maximize-window":"on"}"#).is_ok(), "on stays on");
        ack_and_commit(&mut harness, &mut app, &toplevel);
        assert!(win::is_maximized(&window));

        assert!(run(&mut harness, r#"{"move-window":{"x":300,"y":200}}"#).is_ok());
        ack_and_commit(&mut harness, &mut app, &toplevel);
        assert!(!win::is_maximized(&window));
        assert_eq!(
            harness.state.space.element_location(&window),
            Some(Point::from((300, 200)))
        );
        // The size it had before it was maximized.
        assert_eq!(asked_size(&window), Some(Size::from((300, 200))));
    }

    #[test]
    fn fullscreen_on_another_output_joins_its_workspace() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("A", (1920, 1080), (0, 0));
        harness.add_output("B", (1280, 1024), (1920, 0));
        let mut app = harness.connect();
        let (window, toplevel) = open_toplevel(&mut harness, &mut app);
        let workspace = |harness: &Harness| {
            let set = &harness.state.workspaces.set;
            set.workspace_of(&window)
                .and_then(|id| set.get(id))
                .map(|ws| ws.reference().to_string())
        };
        assert_eq!(workspace(&harness).as_deref(), Some("1"));

        let reply = run(&mut harness, r#"{"fullscreen-window":{"state":"on","output":"B"}}"#).unwrap();
        ack_and_commit(&mut harness, &mut app, &toplevel);
        assert_eq!(reply.output.as_deref(), Some("B"));
        assert_eq!(workspace(&harness).as_deref(), Some("2"));
        assert!(win::is_fullscreen(&window));
        assert_eq!(asked_size(&window), Some(Size::from((1280, 1024))));
        assert_eq!(
            harness.state.space.element_location(&window),
            Some(Point::from((1920, 0)))
        );

        // Its place and size are the output's.
        assert_eq!(
            run(&mut harness, r#"{"move-window":{"x":0,"y":0}}"#).unwrap_err(),
            "unsupported"
        );
        assert!(run(&mut harness, r#"{"fullscreen-window":"off"}"#).is_ok());
        ack_and_commit(&mut harness, &mut app, &toplevel);
        assert!(!win::is_fullscreen(&window));
    }

    #[test]
    fn raise_and_lower_restack_without_moving_the_focus() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let first = open(&mut harness, &mut app);
        let second = open(&mut harness, &mut app);
        assert_eq!(stack(&harness.state), [first.clone(), second.clone()]);
        assert_eq!(harness.state.focused_window(), Some(second.clone()));

        assert!(run(&mut harness, "lower-window").is_ok());
        assert_eq!(stack(&harness.state), [second.clone(), first.clone()]);
        assert_eq!(
            harness.state.focused_window(),
            Some(second.clone()),
            "lowering keeps the focus"
        );
        assert!(run(&mut harness, "raise-window").is_ok());
        assert_eq!(stack(&harness.state), [first.clone(), second.clone()]);
        assert_eq!(harness.state.focused_window(), Some(second));
    }

    #[test]
    fn focus_moves_to_the_previous_window_and_by_direction() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let left = open(&mut harness, &mut app);
        let right = open(&mut harness, &mut app);
        assert!(run(&mut harness, r#"{"move-window":{"x":1500,"y":400}}"#).is_ok());
        assert_eq!(harness.state.focused_window(), Some(right.clone()));

        // Alt-Tab: the other one, then back.
        assert!(run(&mut harness, "focus-window-previous").is_ok());
        assert_eq!(harness.state.focused_window(), Some(left.clone()));
        assert!(run(&mut harness, "focus-window-previous").is_ok());
        assert_eq!(harness.state.focused_window(), Some(right.clone()));

        let left_id = id(&harness, &left);
        let move_left = format!(r#"{{"move-window":{{"id":"{left_id}","x":0,"y":400}}}}"#);
        assert!(run(&mut harness, &move_left).is_ok());
        assert_eq!(
            harness.state.focused_window(),
            Some(right.clone()),
            "moving does not focus"
        );
        assert!(run(&mut harness, r#"{"focus-window-direction":"left"}"#).is_ok());
        assert_eq!(harness.state.focused_window(), Some(left.clone()));
        assert_eq!(
            run(&mut harness, r#"{"focus-window-direction":"up"}"#).unwrap_err(),
            "no-such-window"
        );
        assert!(run(&mut harness, r#"{"focus-window-direction":"right"}"#).is_ok());
        assert_eq!(harness.state.focused_window(), Some(right));

        // (`focus-window` without a selector does not even parse: `skarn-ipc` checks it too.)
        assert_eq!(
            run(&mut harness, r#"{"focus-window":{"title":"no such title"}}"#).unwrap_err(),
            "no-such-window"
        );
    }

    #[test]
    fn tag_window_reevaluates_the_rules_that_match_on_tags() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let rules = crate::config::parse("[[window_rule]]\ntag = \"work\"\nopacity = 0.75\n").unwrap();
        harness.state.effects_apply_config(&rules);
        let mut app = harness.connect();
        let window = open(&mut harness, &mut app);
        assert_eq!(crate::effects::window::resolved(&window).opacity, None);
        assert!(run(&mut harness, r#"{"tag-window":"work"}"#).is_ok());
        assert_eq!(crate::effects::window::resolved(&window).opacity, Some(0.75));
        assert!(run(&mut harness, r#"{"tag-window":"work"}"#).is_ok());
        assert_eq!(crate::effects::window::resolved(&window).opacity, None);
    }

    #[test]
    fn opacity_and_blur_overrides_show_in_the_window_object() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let rules = crate::config::parse("[[window_rule]]\napp_id = \".*\"\nopacity = 0.9\n").unwrap();
        harness.state.effects_apply_config(&rules);
        let mut app = harness.connect();
        let first = open(&mut harness, &mut app);
        let second = open(&mut harness, &mut app);
        let effects = |harness: &Harness, window: &Window| harness.state.ipc_window(window).unwrap().effects;
        let before = effects(&harness, &second);
        assert_eq!(
            (before.opacity, before.blur, before.rules),
            (0.9, BlurSource::Off, vec![1])
        );

        // The focused window by default, another one by id.
        let reply = run(&mut harness, r#"{"set-window-opacity":0.8}"#).unwrap();
        assert_eq!(reply.window.as_deref(), Some(id(&harness, &second).as_str()));
        assert_eq!(effects(&harness, &second).opacity, 0.8);
        let first_id = id(&harness, &first);
        let by_id = format!(r#"{{"set-window-opacity":{{"opacity":0.5,"id":"{first_id}"}}}}"#);
        assert!(run(&mut harness, &by_id).is_ok());
        assert_eq!(effects(&harness, &first).opacity, 0.5);
        assert_eq!(effects(&harness, &first).rules, [1], "the rules still match");

        // Outside the range the action does not even parse, so nothing changes.
        let err = Action::from_value(json!({"set-window-opacity": 2.0})).unwrap_err();
        assert!(err.contains("outside 0.1 ..= 1.0"), "{err}");
        assert_eq!(effects(&harness, &second).opacity, 0.8);

        assert!(run(&mut harness, r#"{"set-window-opacity":"reset"}"#).is_ok());
        assert_eq!(effects(&harness, &second).opacity, 0.9, "back to the rule's");

        // Blur: toggle turns it on (`ipc`), again off; `reset` returns to the rules.
        assert!(run(&mut harness, r#"{"set-window-blur":"toggle"}"#).is_ok());
        assert_eq!(effects(&harness, &second).blur, BlurSource::Ipc);
        assert!(run(&mut harness, r#"{"set-window-blur":"toggle"}"#).is_ok());
        assert_eq!(effects(&harness, &second).blur, BlurSource::Off);
        assert!(run(&mut harness, r#"{"set-window-blur":"on"}"#).is_ok());
        assert_eq!(effects(&harness, &second).blur, BlurSource::Ipc);
        assert!(run(&mut harness, r#"{"set-window-blur":"reset"}"#).is_ok());
        assert_eq!(effects(&harness, &second).blur, BlurSource::Off);
        assert_eq!(
            effects(&harness, &first).blur,
            BlurSource::Off,
            "the other window is untouched"
        );

        assert_eq!(
            run(&mut harness, r#"{"set-window-blur":{"state":"on","id":"nope"}}"#).unwrap_err(),
            "no-such-window"
        );
    }

    #[test]
    fn a_blur_rule_shows_as_the_rule_until_the_ipc_overrides_it() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let rules = crate::config::parse("[[window_rule]]\napp_id = \".*\"\nblur = \"on\"\n").unwrap();
        harness.state.effects_apply_config(&rules);
        let mut app = harness.connect();
        let window = open(&mut harness, &mut app);
        let blur = |harness: &Harness| harness.state.ipc_window(&window).unwrap().effects.blur;
        assert_eq!(blur(&harness), BlurSource::Rule);
        assert!(run(&mut harness, r#"{"set-window-blur":"off"}"#).is_ok());
        assert_eq!(blur(&harness), BlurSource::Off, "off wins over the rule");
        assert!(run(&mut harness, r#"{"set-window-blur":"toggle"}"#).is_ok());
        assert_eq!(blur(&harness), BlurSource::Ipc);
    }

    #[test]
    fn minimize_urgency_and_tags_act_on_the_focused_window() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let window = open(&mut harness, &mut app);

        assert!(run(&mut harness, r#"{"set-window-urgent":"on"}"#).is_ok());
        assert!(win::is_urgent(&window));
        assert!(run(&mut harness, r#"{"set-window-urgent":"toggle"}"#).is_ok());
        assert!(!win::is_urgent(&window));

        assert!(run(&mut harness, r#"{"tag-window":"work"}"#).is_ok());
        assert_eq!(IpcWindowData::of(&window).tags(), ["work"]);
        assert!(
            run(&mut harness, r#"{"tag-window":"work"}"#).is_ok(),
            "toggle removes it"
        );
        assert!(IpcWindowData::of(&window).tags().is_empty());
        assert_eq!(run(&mut harness, r#"{"tag-window":""}"#).unwrap_err(), "invalid-params");
        for n in 0..MAX_TAGS {
            assert!(run(
                &mut harness,
                &format!(r#"{{"tag-window":{{"tag":"t{n}","state":"on"}}}}"#)
            )
            .is_ok());
        }
        assert_eq!(
            run(&mut harness, r#"{"tag-window":{"tag":"one-too-many","state":"on"}}"#).unwrap_err(),
            "invalid-params"
        );

        assert!(
            run(&mut harness, r#"{"minimize-window":"off"}"#).is_ok(),
            "off leaves a shown window"
        );
        assert!(!harness.state.is_minimized(&window));
        assert!(run(&mut harness, "minimize-window").is_ok());
        assert!(harness.state.is_minimized(&window));
        // Minimized, it no longer has the focus: the next window actions have no window.
        assert_eq!(run(&mut harness, "raise-window").unwrap_err(), "no-focused-window");
        assert!(run(&mut harness, "restore-window").is_ok());
        assert!(!harness.state.is_minimized(&window));
        assert_eq!(harness.state.focused_window(), Some(window));
    }

    #[test]
    fn windows_are_named_by_their_ids() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let mut app = harness.connect();
        let first = open(&mut harness, &mut app);
        let second = open(&mut harness, &mut app);
        let (first_id, second_id) = (id(&harness, &first), id(&harness, &second));

        // By id, the window need not have the focus; the reply names it.
        let reply = run(&mut harness, &format!(r#"{{"minimize-window":{{"id":"{first_id}"}}}}"#)).unwrap();
        assert_eq!(reply.window.as_deref(), Some(first_id.as_str()));
        assert!(harness.state.is_minimized(&first));
        assert_eq!(harness.state.focused_window(), Some(second.clone()));
        // A window that is not minimized is left as it is by `restore-window`.
        assert!(run(&mut harness, &format!(r#"{{"restore-window":"{second_id}"}}"#)).is_ok());
        assert_eq!(harness.state.focused_window(), Some(second.clone()));

        // `focus-window` by id restores a minimized window and focuses it.
        let reply = run(&mut harness, &format!(r#"{{"focus-window":"{first_id}"}}"#)).unwrap();
        assert_eq!(reply.window.as_deref(), Some(first_id.as_str()));
        assert!(!harness.state.is_minimized(&first));
        assert_eq!(harness.state.focused_window(), Some(first.clone()));

        // Without `raise`, it gets the keyboard but stays where it is in the stack.
        assert!(run(&mut harness, &format!(r#"{{"lower-window":"{first_id}"}}"#)).is_ok());
        let focus = format!(r#"{{"focus-window":{{"id":"{first_id}","raise":false}}}}"#);
        assert!(run(&mut harness, &focus).is_ok());
        assert_eq!(harness.state.focused_window(), Some(first.clone()));
        assert_eq!(stack(&harness.state), [first.clone(), second.clone()]);

        // Several windows match an app id or title: the most recently focused wins.
        assert!(run(&mut harness, &format!(r#"{{"focus-window":"{second_id}"}}"#)).is_ok());
        assert!(run(&mut harness, r#"{"focus-window":{"title":"SEAT TEST"}}"#).is_ok());
        assert_eq!(harness.state.focused_window(), Some(second));
    }

    #[test]
    fn unknown_ids_sessions_and_layouts_are_errors() {
        let Some(mut harness) = one_output() else {
            return;
        };
        assert_eq!(
            run(&mut harness, r#"{"close-window":"nope"}"#).unwrap_err(),
            "no-such-window"
        );
        assert_eq!(
            run(&mut harness, r#"{"raise-window":"nope"}"#).unwrap_err(),
            "no-such-window"
        );
        assert_eq!(run(&mut harness, "centre-window").unwrap_err(), "no-focused-window");
        assert_eq!(
            run(&mut harness, r#"{"stop-capture":99}"#).unwrap_err(),
            "no-such-session"
        );
        // The harness's keymap has one layout.
        let reply = run(&mut harness, r#"{"switch-keyboard-layout":"next"}"#).unwrap();
        assert_eq!(reply.layout, Some(0));
        assert_eq!(
            run(&mut harness, r#"{"switch-keyboard-layout":"de"}"#).unwrap_err(),
            "invalid-params"
        );
    }

    #[test]
    fn kill_window_never_signals_skarn_itself() {
        let Some(mut harness) = one_output() else {
            return;
        };
        // The test client is connected from this very process: its pid is Skarn's.
        let mut app = harness.connect();
        let _window = open(&mut harness, &mut app);
        assert_eq!(run(&mut harness, "kill-window").unwrap_err(), "no-pid");
    }

    #[test]
    fn spawn_checks_its_directory_and_environment() {
        let Some(mut harness) = one_output() else {
            return;
        };
        let spawn = |cwd: &str, env: &str| format!(r#"{{"spawn":{{"command":["true"],"cwd":{cwd},"env":{env}}}}}"#);
        assert_eq!(
            run(&mut harness, &spawn("\"tmp\"", "{}")).unwrap_err(),
            "invalid-params"
        );
        assert_eq!(
            run(&mut harness, &spawn("\"/\"", r#"{"A=B":"x"}"#)).unwrap_err(),
            "invalid-params"
        );
        assert_eq!(
            run(&mut harness, &spawn("\"/nonexistent/skarn-no-such-dir\"", "{}")).unwrap_err(),
            "io-error"
        );
        let reply = run(&mut harness, &spawn("\"/\"", r#"{"SKARN_TEST":"1"}"#)).unwrap();
        assert!(reply.pid.is_some_and(|pid| pid > 0));

        // (A bad event name does not even parse: `skarn-ipc` checks it too.)
        assert!(run(&mut harness, r#"{"emit-event":{"name":"bar.reload","data":{"x":1}}}"#).is_ok());
        let big = format!(
            r#"{{"emit-event":{{"name":"big","data":"{}"}}}}"#,
            "x".repeat(MAX_EVENT_DATA)
        );
        assert_eq!(run(&mut harness, &big).unwrap_err(), "too-large");
    }

    #[test]
    fn the_panels_actions_are_unsupported_with_the_panel_off() {
        let Some(mut harness) = one_output() else {
            return;
        };
        assert!(!harness.state.panel.enabled);
        for action in [
            r#""lock""#,
            r#"{"panel-toggle":"launcher"}"#,
            r#"{"panel-toggle":{"popup":"power","output":"A"}}"#,
            r#"{"volume":"-5"}"#,
            r#""toggle-mute""#,
            r#"{"media":"play-pause"}"#,
        ] {
            let parsed: Action = action.parse().unwrap();
            let ActionStart::Done(Err(err)) = harness.state.run_action(&parsed, &ActionContext::bind()) else {
                panic!("{action} is refused at once");
            };
            assert_eq!(err.code, ErrorCode::Unsupported, "{action}");
            assert_eq!(err.data, Some(json!({ "feature": "panel" })), "{action}");
        }
        // Locked or not: the panel being off comes first.
        harness.state.lock_abandoned_for_test();
        assert_eq!(
            run(&mut harness, r#"{"panel-toggle":"launcher"}"#).unwrap_err(),
            "unsupported"
        );
    }
}
