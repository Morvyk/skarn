//! KMS/DRM backend: libseat session, udev device discovery, libinput and the main loop.
//!
//! [`run`] wires everything together:
//!
//! 1. a libseat session and the primary GPU (`SKARN_DRM_DEVICE` overrides udev's choice),
//! 2. the compositor state ([`Skarn`]) with all Wayland globals,
//! 3. libinput (events go to [`crate::input`]), the session notifier (pause/resume of DRM
//!    devices and libinput) and the udev monitor (hotplug of GPUs and connectors),
//! 4. the primary GPU ([`device::Device`]): DRM device, GBM, the Vulkan renderer, the
//!    `DrmOutputManager` and one output per connected connector,
//! 5. the dma-buf global with the renderer's formats and, when supported, the explicit sync
//!    global,
//! 6. XWayland, the portal ([`crate::portal`]) and the `[general] startup` commands, which
//!    wait for the portal to be ready.
//!
//! The loop runs until `Super+Shift+E` (or SIGINT/SIGTERM/SIGHUP) clears [`Skarn::running`].
//!
//! Steps 1 and 3 to 5 are KMS's; the rest ([`finish_startup`], [`main_loop`], and per output
//! [`Skarn::finish_output_setup`] behind an [`sink::OutputSink`]) does not care where frames go,
//! so the headless backend ([`headless`], `skarn --headless`) shares it. Code outside the KMS
//! paths asks [`Backend::is_active`] and [`Backend::change_vt`] rather than the libseat session,
//! which headless does not have.

pub mod apply;
mod brightness;
#[cfg(test)]
mod blending_tests;
pub mod damage;
pub mod device;
pub mod hdr;
pub mod headless;
pub mod lease;
#[cfg(test)]
mod lease_tests;
pub mod overlay;
pub mod pacing;
pub mod transfer;
#[cfg(test)]
mod transfer_tests;
pub mod padding;
pub mod render_elements;
pub mod scanner;
pub mod sink;
pub mod surface;
pub mod testctl;
pub mod vrr;

use std::{
    collections::HashMap,
    error::Error,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicI32, Ordering},
    time::Instant,
};

use smithay::{
    backend::{
        allocator::gbm::GbmDevice,
        drm::{DrmDeviceFd, DrmNode, NodeType},
        input::{DeviceCapability, InputEvent},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::ImportMemWl,
        session::{
            libseat::{self, LibSeatSession},
            Event as SessionEvent, Session,
        },
        udev::{all_gpus, primary_gpu, UdevBackend, UdevEvent},
    },
    input::keyboard::LedState,
    output::Output,
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, LoopHandle, Mode, PostAction},
        drm::control::connector,
        input::Libinput,
        rustix,
        wayland_server::Display,
    },
    wayland::{
        dmabuf::DmabufFeedbackBuilder,
        drm_syncobj::{supports_syncobj_eventfd, DrmSyncobjState},
    },
};
use tracing::{debug, error, info, warn};

use crate::{config::Config, cursor::Cursor, render::VulkanRenderer, state::Skarn};
use device::{Device, OutputId};

/// The device of the GPU `node` and, where the frames of its outputs are composed on another
/// GPU (`primary`, [`transfer`]), that GPU's renderer: the two a frame of such an output is
/// drawn with. `None` when either is gone.
pub(crate) fn device_and_composer(
    devices: &mut HashMap<DrmNode, Device>,
    primary: DrmNode,
    node: DrmNode,
) -> Option<(&mut Device, Option<&mut VulkanRenderer>)> {
    if node == primary {
        return devices.get_mut(&node).map(|device| (device, None));
    }
    let (mut own, mut composer) = (None, None);
    for (key, device) in devices.iter_mut() {
        if *key == node {
            own = Some(device);
        } else if *key == primary {
            composer = Some(&mut device.renderer);
        }
    }
    Some((own?, Some(composer?)))
}

/// Runtime switches read from the environment.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// `SKARN_DISABLE_DIRECT_SCANOUT`: always composite, never put client buffers on planes.
    pub disable_direct_scanout: bool,
    /// `SKARN_NO_OVERLAY_PLANES`: hide overlay planes from the compositor (cursor plane stays).
    pub no_overlay_planes: bool,
    /// `SKARN_NVIDIA_OVERLAY_PLANES`: offer overlay planes on NVIDIA too, where they are hidden
    /// by default (KWin hides them there as well: they cause pageflip timeouts).
    pub nvidia_overlay_planes: bool,
    /// `SKARN_DISABLE_10BIT`: only try 8-bit swapchain formats.
    pub disable_10bit: bool,
    /// `SKARN_PRIMARY_SCANOUT_ANY`: allow primary-plane scanout of buffers whose format differs
    /// from the swapchain format.
    pub primary_scanout_any: bool,
    /// `SKARN_DISABLE_HDR`: report every output as HDR-incapable and stay in SDR.
    pub disable_hdr: bool,
    /// `SKARN_HDR_10BIT`: prefer 10-bit PQ (`AB30`) when true, FP16 when false. Unset follows
    /// the output policy: 10-bit on NVIDIA outputs with VRR support, FP16 elsewhere.
    pub hdr_10bit: Option<bool>,
    /// `SKARN_GPU_COPY`: the frames of an output of another GPU always reach it through memory,
    /// never in a dma-buf the two GPUs share ([`transfer`]): for a pair of drivers that take
    /// each other's buffers and show them wrong.
    pub gpu_copy: bool,
}

impl Options {
    /// Reads the switches from the environment. A variable counts as set unless it is empty,
    /// `0` or `false`.
    pub fn from_env() -> Self {
        Options {
            disable_direct_scanout: env_flag("SKARN_DISABLE_DIRECT_SCANOUT"),
            no_overlay_planes: env_flag("SKARN_NO_OVERLAY_PLANES"),
            nvidia_overlay_planes: env_flag("SKARN_NVIDIA_OVERLAY_PLANES"),
            disable_10bit: env_flag("SKARN_DISABLE_10BIT"),
            primary_scanout_any: env_flag("SKARN_PRIMARY_SCANOUT_ANY"),
            disable_hdr: env_flag("SKARN_DISABLE_HDR"),
            hdr_10bit: parse_env_flag(std::env::var("SKARN_HDR_10BIT").ok().as_deref()),
            gpu_copy: env_flag("SKARN_GPU_COPY"),
        }
    }
}

fn env_flag(name: &str) -> bool {
    parse_env_flag(std::env::var(name).ok().as_deref()).unwrap_or(false)
}

fn parse_env_flag(value: Option<&str>) -> Option<bool> {
    value.map(|value| !matches!(value.trim(), "" | "0" | "false" | "no"))
}

/// The backend state owned by [`Skarn`]: KMS, or offscreen outputs when headless.
pub struct Backend {
    /// The libseat session (device access, VT switching); `None` when headless, which opens no
    /// seat, no udev and no libinput. Code outside the KMS paths asks [`Backend::is_active`] and
    /// [`Backend::change_vt`] instead of reaching for it.
    pub session: Option<LibSeatSession>,
    /// The GPU everything is rendered on (render node when available).
    pub primary_gpu: DrmNode,
    /// The primary (KMS) node of that GPU.
    pub primary_node: DrmNode,
    /// Opened GPUs by primary node.
    pub devices: HashMap<DrmNode, Device>,
    /// The lease global of each GPU that has had one, with what it offers and what is leased
    /// ([`lease`]). Kept when the GPU goes: the protocol's objects outlive it.
    pub leasing: lease::Leasings,
    /// The compositor's pointer image.
    pub cursor: Cursor,
    /// Keyboard devices, for LED updates.
    pub keyboards: Vec<smithay::reexports::input::Device>,
    /// Pointing devices, so `[input]` can be re-applied when the config is reloaded.
    pub pointers: Vec<smithay::reexports::input::Device>,
    /// Touchscreens and drawing tablets, for the same.
    pub absolutes: Vec<smithay::reexports::input::Device>,
    /// Environment switches.
    pub options: Options,
    /// The headless backend's own state; `None` on KMS.
    pub headless: Option<headless::HeadlessState>,
    /// `configure-output` overrides by output name, merged over `[outputs]` by
    /// [`Skarn::output_config`] until the next config reload (02 §19.7).
    pub output_overrides: apply::OutputOverrides,
    /// Why the loop was stopped when that is fatal (the GPU was lost): Skarn exits with 1.
    pub fatal: Option<String>,
}

impl Backend {
    /// The current colour state of `output` (SDR when the output is unknown).
    pub fn output_color_state(&self, output: &Output) -> crate::color::OutputColorState {
        output
            .user_data()
            .get::<OutputId>()
            .and_then(|id| self.devices.get(&id.node)?.surfaces.get(&id.crtc))
            .map(|surface| surface.color.state)
            .unwrap_or(crate::color::OutputColorState::SDR)
    }

    /// The libseat seat name (`"headless"` without a session).
    pub fn seat_name(&self) -> String {
        match &self.session {
            Some(session) => session.seat(),
            None => "headless".to_owned(),
        }
    }

    /// Whether the session has the devices (another virtual terminal may have them while it is
    /// paused). Always true when headless: nothing else can take an offscreen output away.
    pub fn is_active(&self) -> bool {
        self.session.as_ref().map_or(true, |session| session.is_active())
    }

    /// Switches to virtual terminal `vt`; a no-op when headless, which has no terminal.
    pub fn change_vt(&mut self, vt: i32) -> Result<(), libseat::Error> {
        match self.session.as_mut() {
            Some(session) => session.change_vt(vt),
            None => {
                debug!(vt, "no virtual terminal to switch to: headless");
                Ok(())
            }
        }
    }

    /// Whether this is the headless backend (no session, no KMS).
    pub fn is_headless(&self) -> bool {
        self.session.is_none()
    }

    /// The primary GPU's device state.
    pub fn primary_device(&self) -> Option<&Device> {
        self.devices.get(&self.primary_node)
    }

    /// The primary GPU's renderer and the node client buffers are imported on.
    pub fn primary_renderer_mut(&mut self) -> Option<(&mut VulkanRenderer, DrmNode)> {
        self.devices
            .get_mut(&self.primary_node)
            .map(|device| (&mut device.renderer, device.render_node))
    }

    /// The renderer every output's scene is made and composed with: the primary GPU's, whatever
    /// GPU the output is of ([`transfer`]).
    pub fn composer_mut(&mut self) -> Option<&mut VulkanRenderer> {
        self.devices.get_mut(&self.primary_node).map(|device| &mut device.renderer)
    }

    /// Whether the outputs of the GPU `node` get their frames from another GPU, the one Skarn
    /// composes on.
    pub fn is_remote(&self, node: DrmNode) -> bool {
        node != self.primary_node
    }

    /// A GBM device of the GPU Skarn composes on, to allocate the buffers frames cross to
    /// another GPU in: the KMS device's, or the render node opened for it where there is no KMS
    /// (headless). `None`, and why in the log, when there is none to be had.
    pub(crate) fn composer_gbm(&self) -> Option<GbmDevice<DrmDeviceFd>> {
        let device = self.primary_device()?;
        if let Some(kms) = &device.kms {
            return Some(kms.gbm.clone());
        }
        let opened = headless::open_render_node(device.render_node)
            .and_then(|fd| GbmDevice::new(fd).map_err(|err| format!("no GBM device on {}: {err}", device.render_node)));
        match opened {
            Ok(gbm) => Some(gbm),
            Err(err) => {
                warn!("no buffers to share with another GPU: {err}");
                None
            }
        }
    }

    /// The name of the output of `connector` of the GPU `node`: the kernel's (`DP-1`), and for
    /// a GPU other than the first one a name that says which where the kernel's is taken
    /// ([`device::Naming`]).
    pub fn output_name(&self, node: DrmNode, connector: &connector::Info) -> String {
        let plain = apply::output_name(connector);
        match self.devices.get(&node).and_then(|device| device.kms.as_ref()) {
            Some(kms) => kms.naming.name(plain),
            None => plain,
        }
    }

    /// Pushes the keyboard LED state to every keyboard.
    pub fn update_led_state(&mut self, led_state: LedState) {
        for keyboard in self.keyboards.iter_mut() {
            keyboard.led_update(led_state.into());
        }
    }

    /// Drops the swapchain buffers of `output` so the next frame is redrawn completely.
    pub fn reset_buffers(&mut self, output: &Output) {
        let Some(id) = output.user_data().get::<OutputId>() else {
            return;
        };
        if let Some(surface) = self
            .devices
            .get_mut(&id.node)
            .and_then(|device| device.surfaces.get_mut(&id.crtc))
        {
            surface.sink.reset_buffers();
        }
    }

    /// Drops the swapchain buffers of every output of `node` (all devices when `None`), so
    /// their next frames are redrawn completely. Used after the output manager's bandwidth
    /// fallbacks rendered frames with an empty element list (mode set, output added or
    /// removed) and after a colour state change that only affects the shader.
    pub fn reset_device_buffers(&mut self, node: Option<DrmNode>) {
        for (device_node, device) in self.devices.iter_mut() {
            if node.is_some_and(|node| node != *device_node) {
                continue;
            }
            for surface in device.surfaces.values_mut() {
                surface.sink.reset_buffers();
            }
        }
    }

    /// Tears down outputs and devices in a well defined order (outputs, then devices, then
    /// the session when `Backend` itself drops).
    pub fn shutdown(&mut self, handle: &LoopHandle<'static, Skarn>) {
        for device in self.devices.values_mut() {
            device.surfaces.clear();
        }
        for (_, device) in self.devices.drain() {
            if let Some(kms) = &device.kms {
                handle.remove(kms.registration_token);
            }
            drop(device);
        }
    }
}

/// Runs the compositor on KMS until it exits (Super+Shift+E, SIGINT, SIGTERM, SIGHUP) or fails.
pub fn run() -> Result<(), Box<dyn Error>> {
    let mut event_loop: EventLoop<'static, Skarn> = EventLoop::try_new()?;
    let display: Display<Skarn> = Display::new()?;

    let (session, session_notifier) = LibSeatSession::new()
        .map_err(|err| format!("cannot open a libseat session (is seatd or logind running?): {err}"))?;
    let seat_name = session.seat();
    info!(seat = seat_name, "libseat session opened");

    let primary_gpu = select_primary_gpu(&seat_name)?;
    let primary_node = primary_gpu
        .node_with_type(NodeType::Primary)
        .and_then(|node| node.ok())
        .unwrap_or(primary_gpu);
    info!(%primary_gpu, %primary_node, "using primary gpu");

    let options = Options::from_env();
    debug!(?options, "backend options");

    // Configuration: a missing file is fine, a broken one falls back to the defaults.
    let config_path = crate::config::config_path();
    let config = match crate::config::load(&config_path) {
        Ok(config) => {
            info!(path = %config_path.display(), "config loaded");
            config
        }
        Err(err) => {
            error!("cannot load the config, using the defaults: {err}");
            crate::config::Config::default()
        }
    };
    // Before the renderer exists: its threads, like every thread and program started from here
    // on, then begin with the defaults instead of what Skarn was started with.
    crate::priority::start(config.general.priority);
    // The cursor theme comes straight from the config (the environment is never modified).
    let cursor_selection = crate::config::cursor_selection(&config.general);
    let backend = Backend {
        session: Some(session.clone()),
        primary_gpu,
        primary_node,
        devices: HashMap::new(),
        leasing: HashMap::new(),
        cursor: Cursor::load_theme(cursor_selection.0.as_deref(), cursor_selection.1),
        keyboards: Vec::new(),
        pointers: Vec::new(),
        absolutes: Vec::new(),
        options,
        headless: None,
        output_overrides: Default::default(),
        fatal: None,
    };

    let mut state = Skarn::new(display, &mut event_loop, backend)?;
    // The config must be in place before the outputs are created so `connector_connected`
    // honours mode/position/enabled/HDR on its first modeset instead of a second one later.
    state.config = config.clone();
    (state.binds, state.switcher_binds) = crate::config::compile_all_binds(&config);
    state.cursor_selection = cursor_selection;
    init_udev(&mut state, &event_loop.handle(), session, session_notifier)?;

    finish_startup(&mut state, &event_loop, &config);
    main_loop(state, event_loop)?;
    Ok(())
}

/// Everything after the outputs exist, shared by every backend: the signal handlers, the
/// configuration's apply pass, XWayland, the IPC socket, the portal, the config watcher and the
/// startup gate.
pub(crate) fn finish_startup(state: &mut Skarn, event_loop: &EventLoop<'static, Skarn>, config: &Config) {
    if let Err(err) = install_signal_handler(&event_loop.handle()) {
        warn!("cannot install signal handlers: {err}");
    }

    // Outputs exist now: the idempotent apply pass (nothing changes when the outputs already
    // match), then start the portal, watch the file for changes and run the startup commands.
    state.apply_config(config);
    state.apply_input_config(config);
    if config.general.xwayland {
        // After the outputs exist, so XWayland is told the scale of the first one.
        state.start_xwayland();
    }
    // Icons and the kit's other slow work leave the main thread from here on (docs/design/panel/02 §5.3).
    state.enable_ui_raster();
    // Before the portal and the startup commands, which must find SKARN_SOCKET (02 §3.2).
    state.start_ipc();
    // After XWayland, whose DISPLAY the portal exports once it is known. `apply_config` above
    // only recorded `[general] portal`.
    state.start_portal();
    // After the portal, before the gate is armed: the gate waits for the helper's bus names.
    state.start_panel();
    if let Err(err) = crate::config::watch::install(&event_loop.handle()) {
        warn!("config live reload is disabled: {err}");
    }
    // The startup commands wait for the portal (2 s at most), so they can use it at once; the
    // XDG autostart entries run with them.
    state.autostart.armed = config.general.autostart;
    state.arm_startup_gate(config.general.startup.clone());
}

/// Dispatches the loop until [`Skarn::running`] is cleared, then shuts down: the IPC, the
/// portal, the environment the user's sessions share, the outputs and the devices. Shared by
/// every backend. An error says why the loop was stopped when that was not an ordinary exit
/// (headless: the GPU was lost).
pub(crate) fn main_loop(mut state: Skarn, mut event_loop: EventLoop<'static, Skarn>) -> Result<(), String> {
    info!(socket = state.socket_name, "skarn is running; press Super+Shift+E to exit");
    // What was started here ends here: a program without its display is of no use, and one
    // that stays behind all the same keeps what it held (a stream to the sound card). Once
    // Skarn is told to stop, those programs are asked to end, and this is until when they may
    // take. The loop goes on meanwhile, so that one which closes its windows properly, or
    // waits for an answer on its way out, gets what it waits for.
    let mut ending: Option<Instant> = None;
    let begin_ending = |state: &mut Skarn| {
        info!("shutting down");
        crate::config::ask_children_to_end(&mut state.children);
        Instant::now() + crate::config::EXIT_GRACE
    };
    loop {
        if !state.running {
            let until = *ending.get_or_insert_with(|| begin_ending(&mut state));
            // A lost GPU serves nobody: the rest of the wait is below.
            if state.children.is_empty() || Instant::now() >= until || state.backend.fatal.is_some() {
                break;
            }
        }
        // While they end, the loop also turns to see that they did (they are reaped below).
        let wait = ending.map(|_| crate::config::EXIT_POLL);
        if let Err(err) = event_loop.dispatch(wait, &mut state) {
            error!("event loop error: {err}");
            state.running = false;
            break;
        }
        state.space.refresh();
        for output in state.space.outputs() {
            smithay::desktop::layer_map_for_output(output).cleanup();
        }
        state.popups.cleanup();
        // After the space dropped dead windows: workspaces left empty go (nothing when no window
        // joined or left one).
        state.workspace_refresh();
        // What stays on top is above whatever this turn raised ([`crate::placement`]).
        state.on_top_refresh();
        // The input method has the keyboard when it may, and only then ([`crate::ime`]).
        state.ime_refresh();
        // Before the focus is looked at: an unlock asked for, a locker that died, the keyboard
        // back on a lock surface.
        state.lock_refresh();
        state.refresh_focus();
        // After the space dropped dead windows: brings the toplevel list up to date (and runs
        // whatever capture work is due); nothing when nothing changed.
        state.capture_refresh();
        // After the toplevel list was synced: the taskbars' handles follow it in the same turn.
        state.ftm_refresh();
        // After everything that changes workspaces this turn: ext-workspace's clients hear of it
        // (one `done`).
        state.workspace_protocol_refresh();
        // After everything that changes an output this turn: wlr-output-management's clients
        // hear of it (one `done`). Nothing while none has the manager.
        state.output_management_refresh();
        // After everything that shows or hides a surface this turn (workspaces, minimizing, output
        // power, the lock): whether an idle inhibitor counts.
        state.idle_refresh();
        // After everything that changes windows, focus, the lock and idle this turn: the helper's
        // completed batches are applied, the panel's UI is told once, what it queued goes out.
        state.panel_refresh();
        // After the helper's batches (a player started or paused) and the covering windows: what
        // holds the idle auto-lock off.
        state.panel_idle_holds_refresh();
        // After everything that changes state this turn: `sync` replies, deadlines, and
        // connections with requests left over.
        state.ipc_refresh();
        // Events that destroy the object they are sent on cannot be sent from the request
        // that created it (see `ColorManagementState::pending_information`).
        state.color_management.flush_information();
        // Exited clients are reaped here (cheap: one non-blocking `waitpid` per child).
        state.reap_children();
        if let Err(err) = state.display_handle.flush_clients() {
            warn!("failed to flush wayland clients: {err}");
        }
    }

    // What still runs of the programs started here is killed: at once after their time in the
    // loop above, after a wait of that long where the loop could not go on.
    let until = ending.unwrap_or_else(|| begin_ending(&mut state));
    crate::config::end_children_by(&mut state.children, until);
    // IPC clients hear `shutdown` and the socket goes before the portal stops.
    state.stop_ipc();
    state.stop_portal();
    state.stop_panel();
    // Once the portal was told to stop, so that it exports nothing more: the environment every
    // session of the user shares goes back to what Skarn found (bounded, half a second at most).
    state.restore_session_env();
    // While the CRTCs are still Skarn's.
    state.gamma_restore_all();
    let handle = event_loop.handle();
    state.backend.shutdown(&handle);
    match state.backend.fatal.take() {
        Some(fatal) => Err(fatal),
        None => Ok(()),
    }
}

/// Chooses the GPU to render on: `SKARN_DRM_DEVICE`, else udev's primary GPU (its render
/// node), else the first GPU of the seat.
fn select_primary_gpu(seat: &str) -> Result<DrmNode, Box<dyn Error>> {
    if let Ok(path) = std::env::var("SKARN_DRM_DEVICE") {
        let node = DrmNode::from_path(&path).map_err(|err| format!("SKARN_DRM_DEVICE={path} is not a drm node: {err}"))?;
        return Ok(node);
    }
    let from_udev = primary_gpu(seat)?.and_then(|path| {
        let node = DrmNode::from_path(&path).ok()?;
        node.node_with_type(NodeType::Render)
            .and_then(|render| render.ok())
            .or(Some(node))
    });
    if let Some(node) = from_udev {
        return Ok(node);
    }
    let gpus: Vec<PathBuf> = all_gpus(seat)?;
    gpus.into_iter()
        .find_map(|path| DrmNode::from_path(path).ok())
        .ok_or_else(|| "no GPU found on the seat".into())
}

/// Sets up libinput, the session notifier, the GPUs and the udev monitor.
fn init_udev(
    state: &mut Skarn,
    handle: &LoopHandle<'static, Skarn>,
    session: LibSeatSession,
    session_notifier: libseat::LibSeatSessionNotifier,
) -> Result<(), Box<dyn Error>> {
    let seat_name = state.seat_name.clone();
    let udev_backend = UdevBackend::new(&seat_name)?;

    // libinput
    let mut libinput_context =
        Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.into());
    libinput_context
        .udev_assign_seat(&seat_name)
        .map_err(|()| format!("failed to assign libinput to seat {seat_name}"))?;
    let libinput_backend = LibinputInputBackend::new(libinput_context.clone());
    handle
        .insert_source(libinput_backend, |mut event, _, state| {
            match &mut event {
                InputEvent::DeviceAdded { device } => {
                    info!(name = %device.name(), "input device added");
                    if device.has_capability(DeviceCapability::Keyboard.into()) {
                        if let Some(led_state) = state.seat.get_keyboard().map(|keyboard| keyboard.led_state()) {
                            device.led_update(led_state.into());
                        }
                        state.backend.keyboards.push(device.clone());
                    }
                    if device.has_capability(DeviceCapability::Pointer.into()) {
                        let settings = crate::config::apply_device_config(device, &state.config.input);
                        if settings.scroll_factor != 1.0 {
                            state.scroll_factors.insert(device.name().into_owned(), settings.scroll_factor);
                        }
                        state.backend.pointers.push(device.clone());
                    }
                    // A touchscreen or a drawing tablet ([`crate::touch`], [`crate::tablet`]).
                    if let Some(kind) = crate::config::devices::absolute_kind(device) {
                        let settings = crate::config::devices::absolute_settings(&state.config.input, &device.name(), kind);
                        crate::config::devices::apply_absolute_settings(device, settings);
                        state.backend.absolutes.push(device.clone());
                        match kind {
                            crate::config::devices::AbsoluteKind::Touchscreen => state.touch_set_present(true),
                            crate::config::devices::AbsoluteKind::Tablet => {
                                state.tablet_added(&smithay::input::tablet::TabletDescriptor::from(&*device));
                            }
                        }
                    }
                    state.ipc.touch(skarn_ipc::Topic::Input);
                }
                InputEvent::DeviceRemoved { device } => {
                    state.release_binds.clear();
                    state.cancel_chord_capture("input device removed");
                    info!(name = %device.name(), "input device removed");
                    state.backend.keyboards.retain(|keyboard| keyboard != device);
                    state.backend.pointers.retain(|pointer| pointer != device);
                    if let Some(kind) = crate::config::devices::absolute_kind(device) {
                        use crate::config::devices::{absolute_kind, AbsoluteKind};
                        state.backend.absolutes.retain(|absolute| absolute != device);
                        match kind {
                            AbsoluteKind::Touchscreen => {
                                let left = state
                                    .backend
                                    .absolutes
                                    .iter()
                                    .any(|other| absolute_kind(other) == Some(AbsoluteKind::Touchscreen));
                                state.touch_set_present(left);
                            }
                            AbsoluteKind::Tablet => {
                                state.tablet_removed(&smithay::input::tablet::TabletDescriptor::from(&*device));
                            }
                        }
                    }
                    state.ipc.touch(skarn_ipc::Topic::Input);
                }
                _ => {}
            }
            state.process_input_event(event);
        })
        .map_err(|err| err.error)?;

    // session pause/resume
    handle
        .insert_source(session_notifier, move |event, _, state| match event {
            SessionEvent::PauseSession => {
                state.cancel_chord_capture("session paused");
                state.release_binds.clear();
                info!("session paused");
                libinput_context.suspend();
                // No key reaches Skarn while another virtual terminal has the keyboard: global
                // shortcuts held down come up now, and their keys' releases, should they come,
                // stay away from clients.
                state.portal.grabs.release_all(state.clock.now().into());
                for kms in state.backend.devices.values_mut().filter_map(|device| device.kms.as_mut()) {
                    kms.drm_output_manager.pause();
                }
                // Nothing can be leased of devices the session does not have.
                for leasing in state.backend.leasing.values_mut() {
                    leasing.suspend();
                }
            }
            SessionEvent::ActivateSession => {
                info!("session activated");
                if libinput_context.resume().is_err() {
                    error!("failed to resume libinput");
                }
                // A dialog that came up while another virtual terminal had the screen is seen
                // only now: it waits before it takes an answer as though it had just appeared.
                state.ui.reshown(state.clock.now().into());
                state.ui_apply();
                let nodes: Vec<DrmNode> = state.backend.devices.keys().copied().collect();
                for node in nodes {
                    if let Some(kms) = state.backend.devices.get_mut(&node).and_then(|device| device.kms.as_mut()) {
                        // Keep the connector state (avoids a modeset flicker); test failures
                        // caused by a foreign master are handled by resetting on demand.
                        if let Err(err) = kms.drm_output_manager.lock().activate(false) {
                            error!(%node, "failed to activate the drm device: {err}");
                            continue;
                        }
                    }
                    state.reclear_powered_off(node);
                    // Forget the in-flight frame first, so the colour requests parked while
                    // the device was inactive are applied at once (before the first frame),
                    // then restore Colorspace / HDR_OUTPUT_METADATA another master may have
                    // changed.
                    state.schedule_repaint_device(node);
                    state.reapply_output_color(node);
                    state.gamma_reapply(node);
                    if let Some(leasing) = state.backend.leasing.get_mut(&node) {
                        leasing.resume();
                    }
                }
                // The lid may have moved while the session did not have the switch.
                state.lid_sync(crate::lid::read_acpi(Path::new(crate::lid::ACPI_LIDS)));
            }
        })
        .map_err(|err| err.error)?;

    // A session started behind a closed lid (a docked laptop): no event tells of it.
    state.lid_sync(crate::lid::read_acpi(Path::new(crate::lid::ACPI_LIDS)));

    // GPUs: the primary one first, which composes; then the others, whose outputs show what it
    // composed ([`transfer`]). One Skarn cannot render on is skipped.
    let primary_node = state.backend.primary_node;
    let primary = udev_backend
        .device_list()
        .find(|(device_id, _)| *device_id == primary_node.dev_id())
        .map(|(device_id, path)| (device_id, path.to_path_buf()));
    match primary {
        Some((device_id, path)) => {
            let node = DrmNode::from_dev_id(device_id)?;
            state
                .device_added(node, &path)
                .map_err(|err| format!("failed to initialise the primary GPU {}: {err}", path.display()))?;
        }
        None => return Err(format!("primary GPU {primary_node} was not found by udev").into()),
    }
    for (device_id, path) in udev_backend.device_list() {
        if device_id == primary_node.dev_id() {
            continue;
        }
        match DrmNode::from_dev_id(device_id) {
            Ok(node) => {
                if let Err(err) = state.device_added(node, path) {
                    warn!("skipping device {}: {err}", path.display());
                }
            }
            Err(err) => warn!("skipping device {}: {err}", path.display()),
        }
    }

    // Formats and globals that need the renderer.
    let Some(device) = state.backend.primary_device() else {
        return Err("the primary GPU did not initialise".into());
    };
    let Some(kms) = device.kms.as_ref() else {
        return Err("the primary GPU has no KMS device".into());
    };
    let drm_fd = kms.drm_output_manager.device().device_fd().clone();
    init_render_globals(state, drm_fd)?;

    // Hotplug.
    handle
        .insert_source(udev_backend, |event, _, state| match event {
            UdevEvent::Added { device_id, path } => match DrmNode::from_dev_id(device_id) {
                Ok(node) => {
                    if let Err(err) = state.device_added(node, &path) {
                        warn!("skipping hotplugged device {}: {err}", path.display());
                    }
                }
                Err(err) => warn!("ignoring hotplugged device {}: {err}", path.display()),
            },
            UdevEvent::Changed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_changed(node);
                }
            }
            UdevEvent::Removed { device_id } => {
                if let Ok(node) = DrmNode::from_dev_id(device_id) {
                    state.device_removed(node);
                }
            }
        })
        .map_err(|err| err.error)?;

    Ok(())
}

/// Creates the globals that need the primary GPU's renderer: the shm formats it can import, the
/// dma-buf global with default feedback on its render node and, when `drm_fd` supports syncobj
/// eventfds, explicit sync. Shared by every backend (headless passes its render node).
pub(crate) fn init_render_globals(state: &mut Skarn, drm_fd: DrmDeviceFd) -> Result<(), Box<dyn Error>> {
    let Some(device) = state.backend.primary_device() else {
        return Err("the primary GPU did not initialise".into());
    };
    let shm_formats: Vec<_> = device.renderer.shm_formats().collect();
    let dmabuf_formats = device.dmabuf_formats.clone();
    let render_node = device.render_node;
    state.shm_state.update_formats(shm_formats);

    let default_feedback = DmabufFeedbackBuilder::new(render_node.dev_id(), dmabuf_formats.iter().copied()).build()?;
    let dmabuf_global = state
        .dmabuf_state
        .create_global_with_default_feedback::<Skarn>(&state.display_handle, &default_feedback);
    state.dmabuf_global = Some(dmabuf_global);
    state.dmabuf_default_feedback = Some(default_feedback);
    info!(formats = dmabuf_formats.iter().count(), "dmabuf global created");

    if supports_syncobj_eventfd(&drm_fd) {
        state.drm_syncobj_state = Some(DrmSyncobjState::new::<Skarn>(&state.display_handle, drm_fd));
        info!("explicit sync (linux-drm-syncobj-v1) enabled");
    } else {
        warn!("the drm device does not support syncobj eventfds; explicit sync is disabled");
    }
    Ok(())
}

/// Write end of the self-pipe used by the signal handler (`-1` until installed).
static SIGNAL_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_signal(_signal: libc::c_int) {
    let fd = SIGNAL_PIPE_WRITE.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = [0u8];
        // SAFETY: write(2) is async-signal-safe and `fd` is the write end of a pipe that is
        // kept open for the lifetime of the process.
        unsafe {
            libc::write(fd, byte.as_ptr().cast(), 1);
        }
    }
}

/// The signals that end Skarn as the exit binding does. SIGHUP is among them because logind,
/// when it stops a session, sends its processes SIGHUP right after SIGTERM (session scopes have
/// `SendSIGHUP=yes`), as does a terminal that hangs up: left to its default, it would end Skarn
/// before the loop saw the SIGTERM, and the environment the user's sessions share would keep
/// Skarn's values (`crate::portal::shared_env`).
const STOP_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// Makes the [`STOP_SIGNALS`] stop the loop cleanly, so that the VT and DRM state and the
/// environment the user's sessions share are restored.
fn install_signal_handler(handle: &LoopHandle<'static, Skarn>) -> std::io::Result<()> {
    on_stop_signals(handle, |state| {
        info!("termination signal received");
        state.running = false;
        state.loop_signal.stop();
    })
}

/// Calls `stop` on the loop of `handle` when one of the [`STOP_SIGNALS`] arrives, as often as
/// they arrive: the handler only writes to a pipe the loop reads, so a signal during the
/// shutdown changes nothing. Once per process.
fn on_stop_signals<D: 'static>(
    handle: &LoopHandle<'static, D>,
    mut stop: impl FnMut(&mut D) + 'static,
) -> std::io::Result<()> {
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
    SIGNAL_PIPE_WRITE.store(write.as_raw_fd(), Ordering::Relaxed);
    // The write end must stay valid for as long as the handler can run.
    std::mem::forget(write);

    for signal in STOP_SIGNALS {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // SAFETY: installs a handler that only performs an async-signal-safe write(2).
        let previous = unsafe { libc::signal(signal, handler) };
        if previous == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error());
        }
    }

    handle
        .insert_source(Generic::new(read, Interest::READ, Mode::Level), move |_, read, data| {
            let mut buffer = [0u8; 16];
            let _ = rustix::io::read(&**read, &mut buffer);
            stop(data);
            Ok(PostAction::Continue)
        })
        .map_err(|err| std::io::Error::other(err.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn an_unset_flag_keeps_the_default_but_false_overrides_it() {
        assert_eq!(parse_env_flag(None), None);
        for value in ["", "0", "false", "no", " 0 "] {
            assert_eq!(parse_env_flag(Some(value)), Some(false));
        }
        assert_eq!(parse_env_flag(Some("1")), Some(true));
    }

    /// The disposition of `signal`.
    fn disposition(signal: libc::c_int) -> libc::sigaction {
        // SAFETY: a null new action only reads the current one into `current`.
        unsafe {
            let mut current: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut current), 0);
            current
        }
    }

    /// When logind stops a session (`loginctl terminate-session`, a display manager ending it),
    /// its processes get SIGTERM and right after it SIGHUP (session scopes have `SendSIGHUP=yes`).
    /// Both must stop the loop, so that Skarn gets to its shutdown, which stops the portal and
    /// puts back the environment the user's sessions share: by default SIGHUP ends the process
    /// before the loop has seen the SIGTERM.
    #[test]
    fn a_session_stop_stops_the_loop() {
        let signals = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
        let before = signals.map(disposition);
        let mut event_loop: EventLoop<'static, usize> = EventLoop::try_new().unwrap();
        on_stop_signals(&event_loop.handle(), |stops: &mut usize| *stops += 1).unwrap();
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for signal in signals {
            assert_eq!(disposition(signal).sa_sigaction, handler, "signal {signal}");
        }

        for signal in [libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: sends `signal` to this thread, whose handler only writes to a pipe.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
        }
        let mut stops = 0;
        event_loop.dispatch(Some(Duration::from_secs(5)), &mut stops).unwrap();
        assert!(stops >= 1);

        // The test binary goes on ending on Ctrl-C.
        for (signal, before) in signals.into_iter().zip(before) {
            // SAFETY: puts back the disposition read before.
            assert_eq!(unsafe { libc::sigaction(signal, &before, std::ptr::null_mut()) }, 0);
        }
    }
}
