//! Skarn's side of the IPC's queries (02 §8.2): what `windows`, `focus`, `outputs` and the other
//! read methods answer, gathered from the compositor's state and built into wire objects by
//! [`super::model`].
//!
//! Every answer is built when it is asked for, from the state as it is at that moment of the loop
//! turn; nothing here is cached, so a query never answers what was true a turn ago. The window set
//! is the toplevel list's (02 I11): a window is listed from the capture pass after its first
//! buffer, and its id is the list's identifier.
//!
//! The IPC also follows the windows through the hooks of [`crate::hooks`] (contract A11):
//! [`Skarn::ipc_window_opened`] remembers what a window was listed as and asks the X11 helper
//! for an X11 client's pid, [`Skarn::ipc_focus_changed`] follows the active window (02 I14), and
//! [`Skarn::ipc_window_closed`] forgets it.

use serde::Serialize;
use serde_json::{json, Value};
use skarn_ipc::{
    model::{
        Anchor, Bind, BindSource, CaptureSession, CaptureTarget, ConfigInfo, Cursor, CursorTarget,
        Effects as IpcEffects, HdrInfo, InputDevice, Keyboard, KeyboardLayout, Layer, Mode, Output as IpcOutput, Peer,
        PidSource, Power, SandboxInfo, SessionState, Size as IpcSize, VrrInfo, Window as IpcWindow, Workspace, X11Info,
    },
    request::{
        BindsReply, CaptureSessionsReply, ConfigReply, CursorReply, FocusReply, InputDevicesReply, KeyboardReply,
        LayersReply, MaybeOutputReply, MaybeWindowReply, MaybeWorkspaceReply, OutputReply, OutputsReply, SessionReply,
        WindowAtReply, WindowReply, WindowsReply, WorkspaceReply, WorkspacesReply,
    },
    ErrorBody, ErrorCode, Request, Topic,
};
use smithay::{
    desktop::{layer_map_for_output, LayerSurface, Window, WindowSurface},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::wayland_server::{Client, Resource},
    utils::{Logical, Point, Size},
    wayland::shell::wlr_layer::{ExclusiveZone, KeyboardInteractivity, Layer as WlrLayer},
    xwayland::xwm::WmWindowType,
};

use super::{
    actions::IpcError,
    model::{self, rect, ActiveWindow, Focused, FrameInsets, Holder, OutputArea, WindowInput},
    window_data::{layer_id, IpcWindowData},
};
use crate::{
    backend::{device::OutputId, scanner::OutputIdentity, surface::SurfaceData},
    capture::{
        toplevels::{clip, ToplevelInfo},
        CaptureSource,
    },
    client::{process_name, ClientRole, ClientState},
    color::ColorMode,
    decor::PointerTarget,
    effects::{
        blurred::client_blur_stands, client::client_blur, layer::LayerEffects, window::WindowEffects, BlurMode,
        BlurSetting,
    },
    power::OutputPower,
    state::{KeyboardFocusTarget, Skarn},
    window as win,
};

/// The reply `value`, as the server sends it.
fn ok<T: Serialize>(value: T) -> Result<Value, IpcError> {
    serde_json::to_value(value)
        .map_err(|err| ErrorBody::new(ErrorCode::InternalError, format!("cannot serialise the reply: {err}")))
}

/// `no-such-<what>`, naming the reference that matched nothing in `data`.
fn no_such(code: ErrorCode, what: &str, field: &str, value: &str) -> IpcError {
    ErrorBody::new(code, format!("no {what} `{value}`")).with_data(json!({ field: value }))
}

/// The IPC's state of the active window, kept in [`super::IpcState`].
pub(crate) type ActiveWindowState = ActiveWindow<Window>;

impl Skarn {
    /// Answers the query `request` (02 §8.2); `None` for every other method. `config-get`
    /// (S1.IPC.7) is not answered here yet; `window-icon` is asynchronous
    /// ([`Skarn::ipc_window_icon`]).
    pub(crate) fn ipc_query(&mut self, request: &Request) -> Option<Result<Value, IpcError>> {
        Some(match request {
            Request::Windows(_) => ok(WindowsReply {
                windows: self.ipc_windows(),
            }),
            Request::Window(params) => match self.ipc_window_by_id(&params.id) {
                Some(window) => ok(WindowReply { window }),
                None => Err(no_such(ErrorCode::NoSuchWindow, "window", "id", &params.id)),
            },
            Request::FocusedWindow(_) => ok(MaybeWindowReply {
                window: self
                    .ipc
                    .active
                    .get()
                    .cloned()
                    .and_then(|window| self.ipc_window(&window)),
            }),
            Request::WindowAt(params) => ok(self.ipc_window_at((params.x, params.y).into())),
            Request::Workspaces(params) => {
                if let Some(name) = &params.output {
                    if self.ipc_output_named(name).is_none() {
                        return Some(Err(no_such(ErrorCode::NoSuchOutput, "output", "output", name)));
                    }
                }
                let workspaces = self
                    .ipc_workspaces()
                    .into_iter()
                    .filter(|ws| params.output.is_none() || ws.output == params.output)
                    .collect();
                ok(WorkspacesReply { workspaces })
            }
            Request::Workspace(params) => match self.ipc_workspaces().into_iter().find(|ws| ws.id == params.id) {
                Some(workspace) => ok(WorkspaceReply { workspace }),
                None => Err(no_such(ErrorCode::NoSuchWorkspace, "workspace", "id", &params.id)),
            },
            Request::FocusedWorkspace(params) => {
                let output = match &params.output {
                    Some(name) => match self.ipc_output_named(name) {
                        Some(output) => Some(output),
                        None => return Some(Err(no_such(ErrorCode::NoSuchOutput, "output", "output", name))),
                    },
                    None => self.focused_output(),
                };
                let id = output.and_then(|output| self.ipc_active_workspace(&output));
                ok(MaybeWorkspaceReply {
                    workspace: id.and_then(|id| self.ipc_workspaces().into_iter().find(|ws| ws.id == id)),
                })
            }
            Request::Outputs(_) => ok(OutputsReply {
                outputs: self.ipc_outputs(),
            }),
            Request::Output(params) => match self.ipc_outputs().into_iter().find(|output| output.name == params.name) {
                Some(output) => ok(OutputReply { output }),
                None => Err(no_such(ErrorCode::NoSuchOutput, "output", "name", &params.name)),
            },
            Request::FocusedOutput(_) => {
                let focused = self.focused_output().map(|output| output.name());
                ok(MaybeOutputReply {
                    output: self
                        .ipc_outputs()
                        .into_iter()
                        .find(|output| Some(&output.name) == focused.as_ref()),
                })
            }
            Request::Focus(_) => ok(FocusReply {
                focus: self.ipc_focus(),
            }),
            Request::Layers(params) => {
                if let Some(name) = &params.output {
                    if self.ipc_output_named(name).is_none() {
                        return Some(Err(no_such(ErrorCode::NoSuchOutput, "output", "output", name)));
                    }
                }
                let layers = self
                    .ipc_layers()
                    .into_iter()
                    .filter(|layer| params.output.is_none() || layer.output == params.output)
                    .collect();
                ok(LayersReply { layers })
            }
            Request::Keyboard(_) => ok(KeyboardReply {
                keyboard: self.ipc_keyboard(),
            }),
            Request::InputDevices(_) => ok(InputDevicesReply {
                devices: self.ipc_input_devices(),
            }),
            Request::Cursor(_) => ok(CursorReply {
                cursor: self.ipc_cursor(),
            }),
            Request::Binds(params) => ok(BindsReply {
                binds: self
                    .ipc_binds()
                    .into_iter()
                    .filter(|bind| params.source.map_or(true, |source| source == bind.source))
                    .collect(),
            }),
            Request::Config(_) => ok(ConfigReply {
                config: self.ipc_config_info(),
            }),
            Request::CaptureSessions(_) => ok(CaptureSessionsReply {
                sessions: self.ipc_capture_sessions(),
            }),
            Request::Session(_) => ok(SessionReply {
                session: self.ipc_session(),
            }),
            _ => return None,
        })
    }

    /*
     * Following the windows (the hooks' IPC lines)
     */

    /// A window was listed (`on_window_opened`): its title and app id now are its initial ones,
    /// and for an X11 window the X11 helper is asked for its client's pid (X-Resource), which
    /// `_NET_WM_PID` stands in for until it answers.
    pub(crate) fn ipc_window_opened(&mut self, window: &Window) {
        IpcWindowData::of(window).set_initial(clip(win::title(window)), clip(win::app_id(window)));
        self.ipc.touch_window(window);
        if let Some(xid) = win::x11_window_id(window) {
            let window = window.clone();
            self.x11_client_pid(xid, move |state, pid| {
                if let Some(pid) = pid {
                    let program = i32::try_from(pid).ok().and_then(process_name);
                    IpcWindowData::of(&window).set_x11_pid(pid, program);
                    state.ipc.touch_window(&window);
                }
            });
        }
    }

    /// The keyboard focus moved (`on_focus_changed`): the active window follows it (02 I14).
    pub(crate) fn ipc_focus_changed(&mut self, focus: Option<&KeyboardFocusTarget>) {
        let focused = match focus {
            Some(KeyboardFocusTarget::Window(window)) => Focused::Window(window.clone()),
            // A window's menu keeps its window active; a layer surface's keeps the last window.
            Some(KeyboardFocusTarget::Popup(popup)) => match self.window_for_surface_tree(popup.wl_surface()) {
                Some(window) => Focused::Window(window),
                None => Focused::Other,
            },
            Some(KeyboardFocusTarget::Layer(_) | KeyboardFocusTarget::Lock(_) | KeyboardFocusTarget::Shell(_)) => {
                Focused::Other
            }
            None => Focused::Nothing,
        };
        // The window that loses the focus and the one that gets it; whether the active window
        // really changed is settled at the end of the turn.
        if let Some(window) = self.ipc.active.get().cloned() {
            self.ipc.touch_window(&window);
        }
        self.ipc.active.focus_changed(focused);
        if let Some(window) = self.ipc.active.get().cloned() {
            self.ipc.touch_window(&window);
        }
        // Who holds the keyboard, which layer has it, and each workspace's last window.
        for topic in [Topic::Focus, Topic::Layers, Topic::Workspaces] {
            self.ipc.touch(topic);
        }
    }

    /// A window is gone (`on_window_closed`): it is not the active window any more, and the
    /// icon file it named may be collected after a grace period.
    pub(crate) fn ipc_window_closed(&mut self, window: &Window) {
        self.ipc.active.window_closed(window);
        self.ipc_icon_window_closed(window);
    }

    /*
     * Windows
     */

    /// Every listed window, in `created_seq` order.
    pub(crate) fn ipc_windows(&self) -> Vec<IpcWindow> {
        let outputs = self.ipc_output_areas();
        self.capture
            .toplevels()
            .map(|info| self.ipc_window_of(info, &outputs))
            .collect()
    }

    /// The listed window with id `id`.
    pub(crate) fn ipc_window_by_id(&self, id: &str) -> Option<IpcWindow> {
        let info = self.capture.toplevel(id)?;
        Some(self.ipc_window_of(info, &self.ipc_output_areas()))
    }

    /// The window object of `window`; `None` when it is not listed.
    pub(crate) fn ipc_window(&self, window: &Window) -> Option<IpcWindow> {
        let info = self.capture.toplevels().find(|info| info.window == window)?;
        Some(self.ipc_window_of(info, &self.ipc_output_areas()))
    }

    /// The id of `window` on the wire: its identifier in the toplevel list, if it is listed.
    pub(crate) fn ipc_window_id(&self, window: &Window) -> Option<String> {
        self.capture
            .toplevels()
            .find(|info| info.window == window)
            .map(|info| info.identifier.to_string())
    }

    /// The `effects` of a window: the opacity it is drawn with in its current state, the blur's
    /// source and the `[[window_rule]]`s that match (EFX contract §8.1).
    fn ipc_window_effects(&self, window: &Window) -> IpcEffects {
        let data = WindowEffects::of(window);
        let resolved = data.resolved();
        let focused = self.ipc.active.get() == Some(window);
        let ipc_blur = data.override_().blur == Some(BlurSetting::On);
        // A blur stands by the client's request when the policy lets it through; and
        // `[blur] enabled = false` withdraws every blur, so nothing is reported as blurred.
        let global = self.effects.blur();
        let client = window.toplevel().and_then(|toplevel| client_blur(toplevel.wl_surface()));
        let (mode, stands) = if global.enabled {
            (resolved.blur, client_blur_stands(&resolved, client.as_ref(), global))
        } else {
            (BlurMode::Off, false)
        };
        model::effects(
            resolved.opacity_for(focused, win::is_fullscreen(window)),
            mode,
            ipc_blur,
            stands,
            data.matched(),
        )
    }

    /// The outputs of the layout, for [`model::window_output`].
    fn ipc_output_areas(&self) -> Vec<OutputArea> {
        self.space
            .outputs()
            .filter_map(|output| {
                Some(OutputArea {
                    name: output.name(),
                    area: rect(self.space.output_geometry(output)?),
                })
            })
            .collect()
    }

    /// The window object of the listed window `info`.
    fn ipc_window_of(&self, info: ToplevelInfo<'_>, outputs: &[OutputArea]) -> IpcWindow {
        let window = info.window;
        let data = IpcWindowData::of(window);
        let set = &self.workspaces.set;
        let workspace = set.workspace_of(window).and_then(|id| set.get(id));
        let mapped = self.space.element_geometry(window);
        let minimized = self.minimized.iter().find(|minimized| minimized.window == *window);
        let size = window.geometry().size;
        // Where it is, or where it returns to: a parked window to its offset on its workspace's
        // output, a minimized one to where it was.
        let parked = set.member(window).and_then(|member| member.parked).and_then(|offset| {
            let area = set.output_area(workspace?.output.as_deref()?)?;
            Some(area.loc + offset)
        });
        let location = mapped
            .map(|geometry| geometry.loc)
            .or(parked)
            .or(minimized.map(|minimized| minimized.location))
            .unwrap_or_default();
        let geometry = rect(smithay::utils::Rectangle::new(location, size));

        let (pid, pid_source, program, sandbox) = self.ipc_window_process(window);
        let (min_size, max_size) = win::size_limits(window);
        let stack = mapped.and_then(|_| {
            self.space
                .elements()
                .filter(|element| !win::is_override_redirect(element))
                .position(|element| element == window)
                .and_then(|index| u32::try_from(index).ok())
        });
        let transient = win::transient_parent(window);
        let initial = data.initial();
        model::window(
            WindowInput {
                id: info.identifier.to_string(),
                created_seq: info.listing_serial,
                title: info.title.to_owned(),
                app_id: info.app_id.to_owned(),
                initial,
                pid,
                pid_source,
                program,
                x11: x11_info(window),
                sandbox,
                workspace: workspace.map(|ws| ws.reference().to_string()),
                workspace_output: workspace.and_then(|ws| ws.output.clone()),
                geometry,
                frame: crate::decor::frame_layout_for(self.decorations.config(), window)
                    .map(|layout| FrameInsets::of(&layout)),
                server_decorated: win::wants_decorations(window),
                min_size: ipc_size(min_size),
                max_size: ipc_size(max_size),
                stack,
                active: self.ipc.active.get() == Some(window),
                focus_seq: win::focus_stamp(window),
                last_focused_ms: win::last_focused(window).map(|time| time.as_millis() as u64),
                minimized: minimized.is_some() || set.member(window).is_some_and(|member| member.minimized),
                maximized: win::is_maximized(window),
                fullscreen: win::is_fullscreen(window),
                urgent: win::is_urgent(window),
                visible: mapped.is_some(),
                transient_for: transient.as_ref().and_then(|(parent, _)| self.ipc_window_id(parent)),
                modal: transient.is_some_and(|(_, modal)| modal),
                idle_inhibiting: win::inhibits_idle(window),
                captured: self.capture.is_captured(info.identifier),
                no_screencast: win::shielded(window),
                always_on_top: win::is_on_top(window),
                pinned: win::is_pinned(window),
                tags: data.tags(),
                icon: data.icon(),
                effects: self.ipc_window_effects(window),
            },
            outputs,
        )
    }

    /// The process behind `window`: its pid and where that came from, its program, and the
    /// sandbox its client connected through.
    pub(crate) fn ipc_window_process(
        &self,
        window: &Window,
    ) -> (Option<u32>, Option<PidSource>, Option<String>, Option<SandboxInfo>) {
        match window.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                let Some(client) = toplevel.wl_surface().client() else {
                    return (None, None, None, None);
                };
                let peer = client_peer(&client);
                let sandbox = client.get_data::<ClientState>().and_then(|state| match &state.role {
                    ClientRole::Sandboxed(context) => Some(SandboxInfo {
                        engine: context.sandbox_engine.clone(),
                        app_id: context.app_id.clone(),
                        instance_id: context.instance_id.clone(),
                    }),
                    _ => None,
                });
                (
                    peer.pid,
                    peer.pid.map(|_| PidSource::Credentials),
                    peer.program,
                    sandbox,
                )
            }
            WindowSurface::X11(surface) => match IpcWindowData::of(window).x11_pid() {
                (Some(pid), program) => (Some(pid), Some(PidSource::X11Res), program, None),
                (None, _) => match surface.pid() {
                    Some(pid) => (
                        Some(pid),
                        Some(PidSource::X11Property),
                        i32::try_from(pid).ok().and_then(process_name),
                        None,
                    ),
                    None => (None, None, None, None),
                },
            },
        }
    }

    /// `window-at`: what is under `pos`, with Skarn's own pointer targeting (decorations count as
    /// their window).
    fn ipc_window_at(&self, pos: Point<f64, Logical>) -> WindowAtReply {
        if self.ui.is_modal() {
            return WindowAtReply {
                over: CursorTarget::Dialog,
                ..WindowAtReply::default()
            };
        }
        match self.pointer_target(pos) {
            Some(PointerTarget::Decoration(window, _)) => WindowAtReply {
                window: self.ipc_window(&window),
                layer: None,
                over: CursorTarget::Decoration,
            },
            Some(PointerTarget::Surface(surface, _)) => {
                if let Some(window) = self.window_for_surface_tree(&surface) {
                    return WindowAtReply {
                        window: self.ipc_window(&window),
                        layer: None,
                        over: CursorTarget::Window,
                    };
                }
                match self.layer_for_surface(&surface) {
                    Some((output, layer)) => WindowAtReply {
                        window: None,
                        layer: Some(self.ipc_layer(&output, &layer)),
                        over: CursorTarget::Layer,
                    },
                    None => WindowAtReply::default(),
                }
            }
            // The panel's surfaces are no window's or layer's.
            Some(PointerTarget::Shell(_)) | None => WindowAtReply::default(),
        }
    }

    /*
     * Workspaces and outputs
     */

    /// Every workspace, numbered ones by number, then special ones by name.
    pub(crate) fn ipc_workspaces(&self) -> Vec<Workspace> {
        let mut workspaces: Vec<Workspace> = self
            .workspace_infos()
            .iter()
            .map(|info| {
                let home = self.workspaces.set.get(info.id).and_then(|ws| ws.home.clone());
                model::workspace(info, home, |window| self.ipc_window_id(window))
            })
            .collect();
        model::sort_workspaces(&mut workspaces);
        workspaces
    }

    /// The regular workspace `output` shows, as its IPC id.
    fn ipc_active_workspace(&self, output: &Output) -> Option<String> {
        let (active, _) = self.shown_workspaces(output);
        Some(self.workspaces.set.get(active?)?.reference().to_string())
    }

    /// The output called `name`.
    fn ipc_output_named(&self, name: &str) -> Option<Output> {
        self.space.outputs().find(|output| output.name() == name).cloned()
    }

    /// The backend's state of `output`, where the backend keeps one (KMS and headless outputs).
    fn ipc_output_surface(&self, output: &Output) -> Option<&SurfaceData> {
        let id = output.user_data().get::<OutputId>()?;
        self.backend.devices.get(&id.node)?.surfaces.get(&id.crtc)
    }

    /// Every output, by position.
    pub(crate) fn ipc_outputs(&self) -> Vec<IpcOutput> {
        let focused = self.focused_output();
        let workspaces = self.ipc_workspaces();
        let mut outputs: Vec<IpcOutput> = self
            .space
            .outputs()
            .map(|output| self.ipc_output(output, focused.as_ref(), &workspaces))
            .collect();
        model::sort_outputs(&mut outputs);
        outputs
    }

    fn ipc_output(&self, output: &Output, focused: Option<&Output>, workspaces: &[Workspace]) -> IpcOutput {
        let name = output.name();
        let physical = output.physical_properties();
        let identity = output.user_data().get::<OutputIdentity>();
        let preferred = output.preferred_mode();
        let mode = |mode: smithay::output::Mode| Mode {
            width: mode.size.w,
            height: mode.size.h,
            refresh_mhz: u32::try_from(mode.refresh).unwrap_or(0),
            preferred: Some(mode) == preferred,
        };
        let surface = self.ipc_output_surface(output);
        let fullscreen = crate::shell::fullscreen_window(output).is_some();
        let vrr = surface
            .map(|surface| VrrInfo {
                supported: surface.vrr.supported(),
                mode: surface.vrr.mode.as_str().to_owned(),
                // What the backend asks for now (the kernel's answer is the backend's).
                active: surface.vrr.desired(fullscreen),
            })
            .unwrap_or_else(|| VrrInfo {
                mode: "off".into(),
                ..VrrInfo::default()
            });
        let hdr = surface
            .map(|surface| {
                let color = &surface.color;
                HdrInfo {
                    capable: color.hdr_capable,
                    mode: color_mode(color.override_mode.unwrap_or(color.mode)).to_owned(),
                    active: color.state.is_hdr(),
                    sdr_white: color.sdr_white,
                    sdr_transfer: match color.sdr_transfer {
                        crate::color::SdrTransfer::Gamma22 => "gamma22",
                        crate::color::SdrTransfer::Srgb => "srgb",
                    }
                    .to_owned(),
                    sdr_saturation: color.sdr_saturation,
                }
            })
            .unwrap_or_else(|| HdrInfo {
                mode: "off".into(),
                sdr_transfer: "gamma22".into(),
                ..HdrInfo::default()
            });
        let (active, special) = self.shown_workspaces(output);
        let reference =
            |id: Option<crate::workspace::WorkspaceId>| Some(self.workspaces.set.get(id?)?.reference().to_string());
        let logical = self.space.output_geometry(output).map(rect).unwrap_or_default();
        IpcOutput {
            description: output.description(),
            make: physical.make,
            model: physical.model,
            serial: identity.map(|identity| identity.serial.clone()).unwrap_or_default(),
            pnp_id: identity.map(|identity| identity.make.clone()).unwrap_or_default(),
            physical_size_mm: (physical.size.w > 0 && physical.size.h > 0).then_some(IpcSize {
                width: physical.size.w,
                height: physical.size.h,
            }),
            logical,
            scale: output.current_scale().fractional_scale(),
            transform: model::transform_name(output.current_transform()).to_owned(),
            mode: output.current_mode().map(mode),
            modes: output.modes().into_iter().map(mode).collect(),
            focused: focused == Some(output),
            power: match self.output_power(output) {
                OutputPower::On => Power::On,
                OutputPower::Off => Power::Off,
            },
            vrr,
            hdr,
            brightness: surface.map(|surface| surface.color.brightness).unwrap_or(1.0),
            zoom: self.zoom.factor(&name),
            work_area: self.work_area(output).map(rect).unwrap_or(logical),
            active_workspace: reference(active),
            special_workspace: reference(special),
            workspaces: workspaces
                .iter()
                .filter(|ws| ws.output.as_deref() == Some(name.as_str()))
                .map(|ws| ws.id.clone())
                .collect(),
            overridden: self.backend.output_overrides.contains(&name),
            name,
        }
    }

    /*
     * Focus, layers, keyboard, cursor
     */

    /// Who holds the keyboard, apart from Skarn's dialogs and the lock screen.
    fn ipc_keyboard_holder(&self) -> Holder {
        let focus = self.keyboard_focus();
        match focus {
            Some(KeyboardFocusTarget::Window(_)) => Holder::Window,
            Some(KeyboardFocusTarget::Layer(layer)) => Holder::Layer(layer_id(&layer)),
            // `Focus.keyboard` says "lock" from `is_locked` itself.
            Some(KeyboardFocusTarget::Lock(_)) => Holder::Nothing,
            // The panel is Skarn's own, as its dialogs are.
            Some(KeyboardFocusTarget::Shell(_)) => Holder::Nothing,
            Some(KeyboardFocusTarget::Popup(popup)) => match self.layer_for_surface(popup.wl_surface()) {
                Some((_, layer)) => Holder::Layer(layer_id(&layer)),
                None => Holder::Window,
            },
            None => Holder::Nothing,
        }
    }

    /// The focus object (02 §7.4).
    pub(crate) fn ipc_focus(&self) -> skarn_ipc::model::Focus {
        let output = self.focused_output();
        model::focus(
            self.ipc.active.get().and_then(|window| self.ipc_window_id(window)),
            output.as_ref().map(Output::name),
            output.as_ref().and_then(|output| self.ipc_active_workspace(output)),
            self.ui.is_modal(),
            self.is_locked(),
            self.ipc_keyboard_holder(),
        )
    }

    /// Every layer surface, bottom to top on each output, the outputs by position.
    pub(crate) fn ipc_layers(&self) -> Vec<Layer> {
        let mut outputs: Vec<Output> = self.space.outputs().cloned().collect();
        outputs.sort_by_key(|output| {
            let loc = self
                .space
                .output_geometry(output)
                .map(|geometry| geometry.loc)
                .unwrap_or_default();
            (loc.x, loc.y, output.name())
        });
        let mut layers = Vec::new();
        for output in &outputs {
            let surfaces: Vec<LayerSurface> = layer_map_for_output(output).layers().cloned().collect();
            for rank in [WlrLayer::Background, WlrLayer::Bottom, WlrLayer::Top, WlrLayer::Overlay] {
                for layer in surfaces.iter().filter(|layer| layer.layer() == rank) {
                    layers.push(self.ipc_layer(output, layer));
                }
            }
        }
        layers
    }

    /// The layer object of `layer`, a surface of `output`'s layer map.
    fn ipc_layer(&self, output: &Output, layer: &LayerSurface) -> Layer {
        let state = layer.cached_state();
        let origin = self
            .space
            .output_geometry(output)
            .map(|geometry| geometry.loc)
            .unwrap_or_default();
        let geometry = layer_map_for_output(output)
            .layer_geometry(layer)
            .map(|mut geometry| {
                geometry.loc += origin;
                rect(geometry)
            })
            .unwrap_or_default();
        let focused = match self.keyboard_focus() {
            Some(KeyboardFocusTarget::Layer(focus)) => focus == *layer,
            Some(KeyboardFocusTarget::Popup(popup)) => self
                .layer_for_surface(popup.wl_surface())
                .is_some_and(|(_, focus)| focus == *layer),
            _ => false,
        };
        let peer = layer
            .wl_surface()
            .client()
            .map(|client| client_peer(&client))
            .unwrap_or_default();
        Layer {
            id: layer_id(layer),
            namespace: layer.namespace().to_owned(),
            output: Some(output.name()),
            layer: match layer.layer() {
                WlrLayer::Background => "background",
                WlrLayer::Bottom => "bottom",
                WlrLayer::Top => "top",
                WlrLayer::Overlay => "overlay",
            }
            .to_owned(),
            geometry,
            anchor: Anchor {
                top: state.anchor.contains(smithay::wayland::shell::wlr_layer::Anchor::TOP),
                bottom: state
                    .anchor
                    .contains(smithay::wayland::shell::wlr_layer::Anchor::BOTTOM),
                left: state.anchor.contains(smithay::wayland::shell::wlr_layer::Anchor::LEFT),
                right: state.anchor.contains(smithay::wayland::shell::wlr_layer::Anchor::RIGHT),
            },
            exclusive_zone: match state.exclusive_zone {
                ExclusiveZone::Exclusive(zone) => i32::try_from(zone).unwrap_or(i32::MAX),
                ExclusiveZone::Neutral => 0,
                ExclusiveZone::DontCare => -1,
            },
            keyboard_interactivity: match state.keyboard_interactivity {
                KeyboardInteractivity::None => "none",
                KeyboardInteractivity::Exclusive => "exclusive",
                KeyboardInteractivity::OnDemand => "on-demand",
            }
            .to_owned(),
            focused,
            pid: peer.pid,
            program: peer.program,
            effects: {
                let resolution = LayerEffects::of(layer).resolution();
                let resolved = resolution.resolved();
                let global = self.effects.blur();
                let client = client_blur(layer.wl_surface());
                let (mode, stands) = if global.enabled {
                    (resolved.blur, client_blur_stands(&resolved, client.as_ref(), global))
                } else {
                    (BlurMode::Off, false)
                };
                model::effects(resolved.opacity_for(true, false), mode, false, stands, resolution.matched)
            },
        }
    }

    /// The keyboard's layouts and settings (02 §7.5).
    pub(crate) fn ipc_keyboard(&mut self) -> Keyboard {
        let settings = self.keyboard_settings.clone();
        let split = |list: &str| -> Vec<String> { list.split(',').map(|item| item.trim().to_owned()).collect() };
        let (shorts, variants) = (split(&settings.layout), split(&settings.variant));
        let mut keyboard = Keyboard {
            rules: settings.rules.clone(),
            model: settings.model.clone(),
            options: settings
                .options
                .split(',')
                .map(str::trim)
                .filter(|option| !option.is_empty())
                .map(str::to_owned)
                .collect(),
            repeat_delay: self.config.general.repeat_delay,
            repeat_rate: self.config.general.repeat_rate,
            ..Keyboard::default()
        };
        let Some(handle) = self.seat.get_keyboard() else {
            return keyboard;
        };
        let (names, current) = handle.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            let names: Vec<String> = xkb.layouts().map(|layout| xkb.layout_name(layout).to_owned()).collect();
            (names, xkb.active_layout().0)
        });
        keyboard.layouts = names
            .into_iter()
            .enumerate()
            .map(|(index, name)| KeyboardLayout {
                name,
                short: shorts.get(index).cloned().unwrap_or_default(),
                variant: variants.get(index).cloned().unwrap_or_default(),
            })
            .collect();
        keyboard.current = current;
        let modifiers = handle.modifier_state();
        keyboard.caps_lock = modifiers.caps_lock;
        keyboard.num_lock = modifiers.num_lock;
        keyboard
    }

    /// The libinput devices (none on a headless seat).
    pub(crate) fn ipc_input_devices(&self) -> Vec<InputDevice> {
        use smithay::reexports::input::DeviceCapability;
        let mut devices: Vec<InputDevice> = Vec::new();
        for device in self.backend.keyboards.iter().chain(&self.backend.pointers).chain(&self.backend.absolutes) {
            let sysname = device.sysname().to_owned();
            if devices.iter().any(|seen| seen.sysname == sysname) {
                continue;
            }
            let capabilities = [
                (DeviceCapability::Keyboard, "keyboard"),
                (DeviceCapability::Pointer, "pointer"),
                (DeviceCapability::Touch, "touch"),
                (DeviceCapability::TabletTool, "tablet"),
                (DeviceCapability::TabletPad, "tablet-pad"),
                (DeviceCapability::Gesture, "gesture"),
                (DeviceCapability::Switch, "switch"),
            ]
            .into_iter()
            .filter(|(capability, _)| device.has_capability(*capability))
            .map(|(_, name)| name.to_owned())
            .collect();
            devices.push(InputDevice {
                name: device.name().into_owned(),
                sysname,
                vendor: device.id_vendor(),
                product: device.id_product(),
                capabilities,
            });
        }
        devices
    }

    /// The pointer (02 §7.6).
    pub(crate) fn ipc_cursor(&self) -> Cursor {
        let location = self.pointer.current_location();
        let output = self.space.output_under(location).next().cloned();
        let origin = output
            .as_ref()
            .and_then(|output| self.space.output_geometry(output))
            .map(|geometry| geometry.loc.to_f64())
            .unwrap_or_default();
        let at = self.ipc_window_at(location);
        Cursor {
            x: location.x,
            y: location.y,
            output: output.as_ref().map(Output::name),
            output_x: location.x - origin.x,
            output_y: location.y - origin.y,
            over: at.over,
            window: at.window.map(|window| window.id),
            layer: at.layer.map(|layer| layer.id),
            hidden: matches!(self.client_cursor, CursorImageStatus::Hidden) && !self.ui.is_modal(),
        }
    }

    /*
     * Binds, config, capture, session
     */

    /// Every bind in match order (contract A28): `[binds]`, the connections' runtime binds, then
    /// the portal's global shortcuts, the switcher's chords.
    pub(crate) fn ipc_binds(&self) -> Vec<Bind> {
        let defaults = |chord: &crate::config::Chord| {
            crate::config::panel_default_binds().into_iter().chain(crate::config::default_binds())
                .find(|bind| bind.chord() == *chord)
        };
        let value = |bind: &crate::config::Keybind| skarn_ipc::bind::BindValue::Bind {
            action: bind.action.clone(), flags: skarn_ipc::bind::BindFlags {
                repeat: bind.repeat, on_release: bind.on_release, when_locked: bind.locked, when_inhibited: bind.inhibited,
            }
        };
        let config = self.binds.iter().map(|bind| {
            let chord = bind.chord();
            let panel_default = crate::config::panel_default_binds().iter().any(|default| default.chord() == chord && default.action == bind.action);
            Bind {
                id: super::binds::config_bind_id(&chord),
                chord: chord.canonical(), description: chord.describe(), source: BindSource::Config,
                origin: if bind.origin == crate::config::BindOrigin::Config { "config" } else if panel_default { "panel-default" } else { "default" }.into(),
                action: Some(bind.action.clone()), value: Some(value(bind)), default_value: defaults(&chord).map(|bind| value(&bind)),
                on: Some(if bind.on_release { skarn_ipc::model::BindOn::Release } else { skarn_ipc::model::BindOn::Press }),
                ..Bind::default()
            }
        });
        let pointer = self.pointer_binds.iter().map(|bind| {
            let chord = bind.chord.describe();
            let action = skarn_ipc::Action::from_value(serde_json::Value::String(bind.action.name().into())).expect("pointer action");
            let default_value = crate::config::default_bind_table().iter().find(|(name, _)| crate::pointer_binds::parse_pointer_chord(name).is_some_and(|c| c == Ok(bind.chord))).map(|(_, value)| value.clone());
            Bind { id: format!("config:{chord}"), description: chord.clone(), chord, origin: bind.origin.as_str().into(),
                source: BindSource::Config, action: Some(action.clone()), value: Some(skarn_ipc::bind::BindValue::action(action)), default_value,
                on: Some(skarn_ipc::model::BindOn::Press), ..Bind::default() }
        });
        // Wheel and swipe bindings ([`crate::gestures`]), listed as the pointer bindings are.
        let trigger = self.trigger_binds.iter().map(|bind| {
            let chord = bind.chord.describe();
            let default_value = crate::config::default_bind_table().iter().find(|(name, _)| crate::gestures::parse_trigger_chord(name).is_some_and(|c| c == Ok(bind.chord))).map(|(_, value)| value.clone());
            let flags = skarn_ipc::bind::BindFlags { repeat: bind.repeat, ..Default::default() };
            Bind { id: format!("config:{chord}"), description: chord.clone(), chord, origin: bind.origin.as_str().into(),
                source: BindSource::Config, action: Some(bind.action.clone()), value: Some(skarn_ipc::bind::BindValue::Bind { action: bind.action.clone(), flags }), default_value,
                on: Some(skarn_ipc::model::BindOn::Press), ..Bind::default() }
        });
        let disabled = self.config.binds.iter().filter(|(_, value)| **value == skarn_ipc::bind::BindValue::Unbind).map(|(name, unbind)| {
            let (chord, default_value) = match crate::config::parse_chord(name) {
                Ok(chord) => (chord.canonical(), defaults(&chord).map(|bind| value(&bind))),
                Err(_) => (name.clone(), crate::config::default_bind_table().get(name).cloned()),
            };
            Bind { id: format!("disabled:{chord}"), description: chord.clone(), chord, origin: "config".into(),
                source: BindSource::Config, value: Some(unbind.clone()), default_value, ..Bind::default() }
        });
        let client = self.ipc.client_binds.iter().map(super::binds::ClientBind::to_model);
        let portal = self.portal.grabs.iter().map(|grab| Bind {
            id: super::binds::portal_bind_id(&grab.app_id, &grab.shortcut_id),
            chord: grab.chord.canonical(),
            description: grab.chord.describe(),
            source: BindSource::Portal,
            app_id: Some(grab.app_id.clone()),
            ..Bind::default()
        });
        // The switcher's chords are tried after those (`KeyFilter`), so they are listed last.
        let switcher = self.switcher_binds.iter().map(|bind| {
            let chord = bind.chord();
            Bind {
                id: super::binds::config_bind_id(&chord),
                chord: chord.canonical(),
                description: chord.describe(),
                source: BindSource::Config,
                action: Some(bind.action.clone()),
                origin: "switcher".into(), value: Some(value(bind)),
                on: Some(if bind.on_release { skarn_ipc::model::BindOn::Release } else { skarn_ipc::model::BindOn::Press }),
                ..Bind::default()
            }
        });
        config.chain(pointer).chain(trigger).chain(client).chain(portal).chain(switcher).chain(disabled).collect()
    }

    /// The config file's state (02 §7.9).
    pub(crate) fn ipc_config_info(&self) -> ConfigInfo {
        ConfigInfo {
            path: crate::config::config_path().display().to_string(),
            ..self.ipc.config_info.clone()
        }
    }

    /// The capture sessions (02 §7.9), by id.
    pub(crate) fn ipc_capture_sessions(&self) -> Vec<CaptureSession> {
        self.capture
            .session_summaries()
            .into_iter()
            .filter_map(|summary| {
                let target = match &summary.source {
                    CaptureSource::Output(output) => CaptureTarget::Output(output.upgrade()?.name()),
                    CaptureSource::Toplevel(identifier) => CaptureTarget::Window(identifier.to_string()),
                    CaptureSource::AllOutputs => CaptureTarget::AllOutputs,
                    CaptureSource::Invalid => return None,
                };
                let portal = summary
                    .client
                    .as_ref()
                    .and_then(|client| client.get_data::<ClientState>())
                    .is_some_and(|state| matches!(state.role, ClientRole::Portal));
                Some(CaptureSession {
                    id: summary.id,
                    kind: if summary.cursor { "cursor" } else { "image" }.to_owned(),
                    target,
                    client: summary.client.as_ref().map(client_peer).unwrap_or_default(),
                    portal,
                    since_ms: summary.started.as_millis() as u64,
                })
            })
            .collect()
    }

    /// The session's state (02 §7.9, contract A20, A31).
    pub(crate) fn ipc_session(&self) -> SessionState {
        let holds = self.panel_idle_holds();
        SessionState {
            locked: self.is_locked(),
            idle_inhibited: self.idle_inhibited(),
            lock_held_by: holds.lock.names(),
            screen_off_held_by: holds.screen_off.names(),
            last_activity_ms: self.last_activity_ms(),
        }
    }
}

/// Who a Wayland client is, as far as its connection says: its pid (`SO_PEERCRED`) and program.
/// XWayland, the portal and its dialogs have neither.
fn client_peer(client: &Client) -> Peer {
    match client.get_data::<ClientState>() {
        Some(state) => Peer {
            pid: state.pid,
            program: state.program.clone(),
        },
        None => Peer::default(),
    }
}

/// The X11 side of `window`; `None` for a Wayland window.
fn x11_info(window: &Window) -> Option<X11Info> {
    let surface = window.x11_surface()?;
    Some(X11Info {
        window_id: surface.window_id(),
        class: surface.class(),
        instance: surface.instance(),
        window_type: surface.window_type().map(|kind| {
            match kind {
                WmWindowType::Combo => "combo",
                WmWindowType::Desktop => "desktop",
                WmWindowType::Dnd => "dnd",
                WmWindowType::Dock => "dock",
                WmWindowType::DropdownMenu => "dropdown-menu",
                WmWindowType::Dialog => "dialog",
                WmWindowType::Menu => "menu",
                WmWindowType::Notification => "notification",
                WmWindowType::Normal => "normal",
                WmWindowType::PopupMenu => "popup-menu",
                WmWindowType::Splash => "splash",
                WmWindowType::Toolbar => "toolbar",
                WmWindowType::Tooltip => "tooltip",
                WmWindowType::Utility => "utility",
            }
            .to_owned()
        }),
        startup_id: surface.startup_id(),
    })
}

/// A size limit on the wire (0 = none).
fn ipc_size(size: Size<i32, Logical>) -> IpcSize {
    IpcSize {
        width: size.w.max(0),
        height: size.h.max(0),
    }
}

/// `hdr` as `[outputs]` spells it.
fn color_mode(mode: ColorMode) -> &'static str {
    match mode {
        ColorMode::Sdr => "off",
        ColorMode::Hdr => "on",
        ColorMode::Auto => "auto",
    }
}
