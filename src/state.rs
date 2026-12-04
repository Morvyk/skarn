//! Global compositor state.
//!
//! [`Skarn`] owns the Wayland display, the desktop [`Space`], the seat and every protocol
//! state object. All Wayland protocol handlers that are not part of the xdg-shell live here
//! (the shell handlers are in [`crate::shell`], client roles and `wp_security_context_v1` in
//! [`crate::client`], the capture protocols under [`crate::capture`], the portal's supervisor
//! under [`crate::portal`], input dispatch in [`crate::input`] and the KMS backend under
//! [`crate::backend`]; notifications that cross subsystems go through [`crate::hooks`]). The
//! per-frame bookkeeping helpers (`pre_repaint`, `post_repaint`, presentation feedback) that the
//! backend calls around every render are also implemented here because they only touch Wayland
//! state.

use std::{borrow::Cow, collections::HashMap, error::Error, time::Duration};

use crate::capture::CaptureState;
use crate::client::{client_role, may_create_security_contexts, ClientRole, ClientState, RetryingListener};
use crate::color::{
    protocol::{ColorManagementHandler, ColorManagementState},
    OutputColorState,
};
use crate::config::{Config, Keybind};
use crate::decor::Decorations;
use crate::effects::protocol::{BackgroundEffectHandler, BackgroundEffectState};
use crate::foreign::ForeignState;
use crate::portal::PortalState;
use crate::ui::Ui;

use smithay::{
    backend::{
        input::KeyState,
        renderer::{
            element::{default_primary_scanout_output_compare, utils::select_dmabuf_feedback, RenderElementStates},
            utils::on_commit_buffer_handler,
            ImportDma,
        },
    },
    desktop::{
        utils::{
            surface_presentation_feedback_flags_from_states, surface_primary_scanout_output,
            update_surface_primary_scanout_output, with_surfaces_surface_tree, OutputPresentationFeedback,
        },
        PopupKind, PopupManager, Space, Window,
    },
    xwayland::{X11Surface, XWaylandClientData},
    input::{
        keyboard::{KeyboardTarget, Keycode, KeysymHandle, LedState, ModifiersState, XkbConfig},
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData, Focus, PointerHandle},
        Seat, SeatHandler, SeatState,
    },
    output::Output,
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction},
        wayland_protocols::xdg::toplevel_icon::v1::server::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1,
        wayland_server::{
            backend::ClientId,
            protocol::{
                wl_buffer::WlBuffer, wl_output::WlOutput, wl_surface::WlSurface,
            },
            Client, Display, DisplayHandle, Resource,
        },
    },
    utils::{Clock, IsAlive, Logical, Monotonic, Point, Serial, Time},
    wayland::{
        buffer::BufferHandler,
        commit_timing::{CommitTimerBarrierStateUserData, CommitTimerStateUserData, CommitTimingManagerState},
        compositor::{
            add_blocker, add_post_commit_hook, add_pre_commit_hook, get_parent, is_sync_subsurface, with_states,
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, RegionAttributes,
            SurfaceAttributes, SurfaceData,
        },
        cursor_shape::CursorShapeManagerState,
        pointer_constraints::{with_pointer_constraint, PointerConstraint, PointerConstraintsHandler, PointerConstraintsState},
        dmabuf::{get_dmabuf, DmabufFeedback, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState},
        fifo::{FifoBarrierCachedState, FifoManagerState},
        fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState},
        output::{OutputHandler, OutputManagerState},
        presentation::PresentationState,
        relative_pointer::RelativePointerManagerState,
        seat::WaylandFocus,
        security_context::SecurityContextState,
        selection::data_device::{DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler},
        shell::xdg::{decoration::XdgDecorationState, XdgShellState},
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
        xwayland_shell::XWaylandShellState,
    },
};
use smithay::backend::allocator::dmabuf::Dmabuf;
use tracing::{debug, error, info, warn};

use crate::backend::Backend;

/// Default keyboard repeat delay in milliseconds (`[general] repeat_delay`).
pub const KEY_REPEAT_DELAY_MS: i32 = 600;
/// Default keyboard repeat rate in characters per second (`[general] repeat_rate`).
pub const KEY_REPEAT_RATE: i32 = 25;

/// A surface being dragged as a drag-and-drop icon.
#[derive(Debug)]
pub struct DndIcon {
    /// The icon surface.
    pub surface: WlSurface,
    /// Offset of the icon relative to the pointer.
    pub offset: Point<i32, Logical>,
}

/// Where keyboard input goes: a toplevel window or a popup that grabbed the keyboard.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum KeyboardFocusTarget {
    /// A toplevel window (input is delivered to its xdg_toplevel surface).
    Window(Window),
    /// A popup holding an explicit grab.
    Popup(PopupKind),
    /// A layer surface that asked for the keyboard (a launcher, a lock screen).
    Layer(smithay::desktop::LayerSurface),
    /// An ext-session-lock surface: while the session is locked, the only target there is
    /// ([`crate::lock`]).
    Lock(WlSurface),
    /// One of the panel's surfaces (the launcher, the clipboard manager, a popup clicked into):
    /// no client has the keyboard, and the key filter hands every key to the panel's host
    /// ([`crate::panel::host::focus`]).
    Shell(crate::panel::host::focus::ShellFocus),
}

impl KeyboardFocusTarget {
    /// The Wayland surface behind the target. An X11 window has none until XWayland has
    /// associated one with it.
    pub fn surface(&self) -> Option<WlSurface> {
        match self {
            KeyboardFocusTarget::Window(window) => window.wl_surface().map(|surface| surface.into_owned()),
            KeyboardFocusTarget::Popup(popup) => Some(popup.wl_surface().clone()),
            KeyboardFocusTarget::Layer(layer) => Some(layer.wl_surface().clone()),
            KeyboardFocusTarget::Lock(surface) => Some(surface.clone()),
            KeyboardFocusTarget::Shell(_) => None,
        }
    }

    /// Whether the target is `window`.
    pub fn same_window(&self, window: &Window) -> bool {
        matches!(self, KeyboardFocusTarget::Window(focused) if focused == window)
    }

    /// Whether the target is an X11 window.
    pub fn is_x11(&self) -> bool {
        matches!(self, KeyboardFocusTarget::Window(window) if window.x11_surface().is_some())
    }

    /// The X11 surface behind the target, if it is an X11 window.
    fn x11_surface(&self) -> Option<&X11Surface> {
        match self {
            KeyboardFocusTarget::Window(window) => window.x11_surface(),
            KeyboardFocusTarget::Popup(_)
            | KeyboardFocusTarget::Layer(_)
            | KeyboardFocusTarget::Lock(_)
            | KeyboardFocusTarget::Shell(_) => None,
        }
    }
}

impl IsAlive for KeyboardFocusTarget {
    fn alive(&self) -> bool {
        match self {
            KeyboardFocusTarget::Window(window) => window.alive(),
            KeyboardFocusTarget::Popup(popup) => popup.alive(),
            KeyboardFocusTarget::Layer(layer) => layer.alive(),
            KeyboardFocusTarget::Lock(surface) => surface.alive(),
            KeyboardFocusTarget::Shell(shell) => shell.alive(),
        }
    }
}

impl WaylandFocus for KeyboardFocusTarget {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        match self {
            KeyboardFocusTarget::Window(window) => window.wl_surface(),
            KeyboardFocusTarget::Popup(popup) => Some(Cow::Borrowed(popup.wl_surface())),
            KeyboardFocusTarget::Layer(layer) => Some(Cow::Borrowed(layer.wl_surface())),
            KeyboardFocusTarget::Lock(surface) => Some(Cow::Borrowed(surface)),
            KeyboardFocusTarget::Shell(_) => None,
        }
    }
}

impl From<Window> for KeyboardFocusTarget {
    fn from(window: Window) -> Self {
        KeyboardFocusTarget::Window(window)
    }
}

impl From<PopupKind> for KeyboardFocusTarget {
    fn from(popup: PopupKind) -> Self {
        KeyboardFocusTarget::Popup(popup)
    }
}

/// Only used by Smithay's popup grabs, whose root is an xdg-shell window or a layer surface (a
/// bar's menu); an X11 window can never be the root of an `xdg_popup`, nor can one of the
/// panel's surfaces, which are not Wayland surfaces.
impl From<KeyboardFocusTarget> for WlSurface {
    fn from(target: KeyboardFocusTarget) -> Self {
        target
            .surface()
            .expect("a popup grab's root always has a wayland surface")
    }
}

/// Keyboard events go to the X11 window itself for X clients (XWayland needs the focus
/// change, not just the surface) and to the Wayland surface otherwise. A panel surface has
/// neither and hears nothing here: the key filter hands its keys over before Smithay would.
impl KeyboardTarget<Skarn> for KeyboardFocusTarget {
    fn enter(&self, seat: &Seat<Skarn>, data: &mut Skarn, keys: Vec<KeysymHandle<'_>>, serial: Serial) {
        match (self.x11_surface(), self.surface()) {
            (Some(x11), _) => KeyboardTarget::enter(x11, seat, data, keys, serial),
            (None, Some(surface)) => KeyboardTarget::enter(&surface, seat, data, keys, serial),
            (None, None) => {}
        }
    }

    fn leave(&self, seat: &Seat<Skarn>, data: &mut Skarn, serial: Serial) {
        match (self.x11_surface(), self.surface()) {
            (Some(x11), _) => KeyboardTarget::leave(x11, seat, data, serial),
            (None, Some(surface)) => KeyboardTarget::leave(&surface, seat, data, serial),
            (None, None) => {}
        }
    }

    fn key(
        &self,
        seat: &Seat<Skarn>,
        data: &mut Skarn,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: smithay::backend::input::InputTime,
    ) {
        match (self.x11_surface(), self.surface()) {
            (Some(x11), _) => KeyboardTarget::key(x11, seat, data, key, state, serial, time),
            (None, Some(surface)) => KeyboardTarget::key(&surface, seat, data, key, state, serial, time),
            (None, None) => {}
        }
    }

    fn modifiers(&self, seat: &Seat<Skarn>, data: &mut Skarn, modifiers: ModifiersState, serial: Serial) {
        match (self.x11_surface(), self.surface()) {
            (Some(x11), _) => KeyboardTarget::modifiers(x11, seat, data, modifiers, serial),
            (None, Some(surface)) => KeyboardTarget::modifiers(&surface, seat, data, modifiers, serial),
            (None, None) => {}
        }
    }
}

/// The compositor.
pub struct Skarn {
    /// Handle to the Wayland display.
    pub display_handle: DisplayHandle,
    /// Handle to the calloop event loop (for inserting timers and sources).
    pub handle: LoopHandle<'static, Skarn>,
    /// Stops the event loop.
    pub loop_signal: LoopSignal,
    /// Cleared by the exit key binding; the main loop stops when it is `false`.
    pub running: bool,
    /// Monotonic clock used for frame timing and presentation feedback.
    pub clock: Clock<Monotonic>,
    /// Name of the Wayland socket (also exported as `WAYLAND_DISPLAY`).
    pub socket_name: String,
    /// Name of the libseat seat.
    pub seat_name: String,

    /// All mapped toplevel windows.
    pub space: Space<Window>,
    /// xdg popups.
    pub popups: PopupManager,

    /// `wl_compositor` state.
    pub compositor_state: CompositorState,
    /// `xdg_wm_base` state.
    pub xdg_shell_state: XdgShellState,
    /// `zwlr_layer_shell_v1` state (panels, launchers, wallpapers).
    pub layer_shell_state: smithay::wayland::shell::wlr_layer::WlrLayerShellState,
    /// `zxdg_decoration_manager_v1` state.
    pub xdg_decoration_state: XdgDecorationState,
    /// `wl_shm` state.
    pub shm_state: ShmState,
    /// `zwp_linux_dmabuf_v1` state (the global is created by the backend once a renderer exists).
    pub dmabuf_state: DmabufState,
    /// The dmabuf global, once created.
    pub dmabuf_global: Option<DmabufGlobal>,
    /// The default dmabuf feedback (render node + renderer formats).
    pub dmabuf_default_feedback: Option<DmabufFeedback>,
    /// `wp_linux_drm_syncobj_manager_v1` state, when the DRM device supports syncobj eventfds.
    pub drm_syncobj_state: Option<DrmSyncobjState>,
    /// `wl_output` / `xdg_output` state.
    pub output_manager_state: OutputManagerState,
    /// `wl_seat` state.
    pub seat_state: SeatState<Skarn>,
    /// `wl_data_device_manager` state.
    pub data_device_state: DataDeviceState,
    /// `wp_presentation` state.
    pub presentation_state: PresentationState,
    /// `wp_fractional_scale_manager_v1` state.
    pub fractional_scale_state: FractionalScaleManagerState,
    /// `wp_viewporter` state.
    pub viewporter_state: ViewporterState,
    /// `wp_fifo_manager_v1` state.
    pub fifo_manager_state: FifoManagerState,
    /// `wp_commit_timing_manager_v1` state.
    pub commit_timing_manager_state: CommitTimingManagerState,
    /// `wp_security_context_manager_v1` state (sandboxed clients, see [`crate::client`]).
    pub security_context_state: SecurityContextState,

    /// The one seat.
    pub seat: Seat<Skarn>,
    /// The seat's pointer.
    pub pointer: PointerHandle<Skarn>,
    /// What the pointer looks like right now: [`Skarn::client_cursor`] unless the compositor's
    /// UI ([`Skarn::ui_cursor`]), a panel surface ([`Skarn::shell_cursor`]) or a decoration under
    /// the pointer ([`Skarn::decoration_cursor`]) overrides it, in that order. Recomputed by
    /// [`Skarn::refresh_cursor_status`]; everything that draws the pointer reads this.
    pub cursor_status: CursorImageStatus,
    /// The image the focused client asked for (`wl_pointer.set_cursor` or
    /// `wp_cursor_shape_v1`), the single source of truth over client surfaces: it only
    /// changes when a client asks (or when the focus leaves every surface, where Smithay
    /// resets it to the arrow). Hidden cursors and custom surfaces stay exactly as set.
    pub client_cursor: CursorImageStatus,
    /// The shape the compositor shows while the pointer is over a decoration (resize arrows
    /// on borders, the arrow on titlebars); `None` over client surfaces and the background.
    pub decoration_cursor: Option<CursorIcon>,
    /// The shape the compositor's UI shows while one of its dialogs is up (wherever the pointer
    /// is: the dialog holds the pointer); `None` otherwise.
    pub ui_cursor: Option<CursorIcon>,
    /// The shape the panel shows while the pointer is over one of its surfaces (or drags on
    /// one); `None` otherwise. Below the dialogs', above the decorations' (02 §9.2).
    pub shell_cursor: Option<CursorIcon>,
    /// The shape an interactive move or resize shows while it runs (the move arrows, the
    /// resize arrow of its edges), wherever the pointer is; `None` otherwise. Below the
    /// dialogs', above everything else.
    pub grab_cursor: Option<CursorIcon>,
    /// `wp_cursor_shape_manager_v1` state.
    pub cursor_shape_manager_state: CursorShapeManagerState,
    /// `zwp_pointer_constraints_v1` state (pointer lock/confine for games).
    pub pointer_constraints_state: PointerConstraintsState,
    /// Key codes whose press was intercepted by a binding; the matching release is swallowed too.
    pub suppressed_keys: Vec<Keycode>,
    pub release_binds: Vec<(Keycode, crate::config::Action, crate::input::InputSource, crate::input::RepeatScope)>,
    /// The binding on a modifier key alone whose key is down: it runs when the key comes up,
    /// unless another key or a button goes down first ([`crate::input::KeyAction::TapBind`]).
    pub tap_bind: Option<(Keycode, crate::config::Action, crate::input::InputSource, crate::input::RepeatScope)>,
    /// The drag-and-drop icon surface while a drag is in progress.
    pub dnd_icon: Option<DndIcon>,

    /// The KMS/DRM backend (session, devices, outputs, renderer).
    pub backend: Backend,

    /// The active configuration (defaults until the config file is loaded).
    pub config: Config,
    /// Window, layer and panel effects: the compiled rules and their generation (milestone EFX).
    pub effects: crate::effects::Effects,
    /// The xkb settings the keymap was built from, so a reload only rebuilds it on a change.
    pub keyboard_settings: crate::config::keyboard::XkbSettings,
    /// Key bindings compiled from the configuration.
    pub binds: Vec<Keybind>,
    /// The switcher's chords, which the key filter tries after the runtime binds and the global
    /// shortcuts ([`crate::switcher::claim_binds`]).
    pub switcher_binds: Vec<Keybind>,
    /// The window drag's edge snapping: the zone shown and its ghost ([`crate::snap`]).
    pub snap: crate::snap::SnapState,
    /// Pointer bindings (`Super` + drag) compiled from the configuration: Skarn's defaults until
    /// the config file is applied ([`crate::pointer_binds`]).
    pub pointer_binds: Vec<crate::pointer_binds::PointerBind>,
    /// Wheel and swipe bindings (`Super+WheelUp`, `Swipe3Left`), compiled like those
    /// ([`crate::gestures`]).
    pub trigger_binds: Vec<crate::gestures::TriggerBind>,
    /// What the wheel and the swipe in progress have got to towards a binding.
    pub gestures: crate::gestures::GestureTracks,
    /// Some window may be kept on top ([`crate::placement`]): the stack is looked at each turn.
    pub on_top_any: bool,
    /// The seat's input method ([`crate::ime`]).
    pub ime: crate::ime::ImeState,
    /// The fingers on touchscreens ([`crate::touch`]).
    pub touch: crate::touch::TouchState,
    /// Drawing tablets and their tools ([`crate::tablet`]).
    pub tablet: crate::tablet::TabletState,
    /// The cursor theme and size [`Backend::cursor`] was loaded with (see
    /// [`crate::config::cursor_selection`]); a reload only happens when the config differs.
    pub cursor_selection: crate::config::CursorSelection,
    /// Processes started by `spawn` bindings and `[general] startup`, reaped with
    /// [`Skarn::reap_children`] once per main-loop turn and before every spawn.
    pub children: Vec<std::process::Child>,
    /// `wp_color_manager_v1` state.
    pub color_management: ColorManagementState,
    /// `ext-background-effect-v1` and KDE's blur protocol (see [`crate::effects::protocol`]).
    pub background_effect: BackgroundEffectState,
    /// Window decoration resources (fonts, icons, config).
    pub decorations: Decorations,
    /// Screen capture (see [`crate::capture`]).
    pub capture: CaptureState,
    /// xdg-desktop-portal-skarn: its process, the session environment, the startup gate (see
    /// [`crate::portal`]).
    pub portal: PortalState,
    /// The `[general] gtk_button_layout` last applied (see [`crate::gtk`]); `None` before the
    /// first.
    pub gtk_button_layout: Option<String>,
    /// The applications (their application ids, lower case) whose windows screen captures must
    /// not show, the ones they open later included: `set-window-no-screencast` with `app`, which
    /// is what the panel's menu of an opened app sends ([`crate::capture::shield`]).
    pub no_screencast_apps: std::collections::BTreeSet<String>,
    /// The `scroll_factor` of each pointing device that has one other than 1, by the device's
    /// name ([`Skarn::apply_pointer_config`], [`Skarn::scroll_factor`]).
    pub scroll_factors: std::collections::BTreeMap<String, f64>,
    /// Skarn's own panel (see [`crate::panel`]); nothing of it runs while `[general] panel` is
    /// false.
    pub panel: crate::panel::Panel,
    /// The dialogs the compositor draws itself (see [`crate::ui`]).
    pub ui: Ui,
    /// xdg-foreign: the windows clients exported, by handle (see [`crate::foreign`]).
    pub foreign: ForeignState,
    /// Minimized windows, unmapped from the space, least recently minimized first (they stay
    /// members of their workspaces, which keep their places).
    pub minimized: Vec<MinimizedWindow>,
    /// What is animating on the display: windows opening, closing, minimizing, resizing and
    /// workspaces sliding (see [`crate::anim`]).
    pub anim: crate::anim::Anim,
    /// The last left click on a titlebar, for double-click detection.
    pub last_titlebar_click: Option<(Window, std::time::Instant)>,
    /// The decoration under the pointer (hover highlight, resize cursor).
    pub decoration_hover: Option<(Window, crate::decor::DecorationHit)>,
    /// The interactive move or resize the pointer is running.
    pub interactive: Option<crate::shell::Interactive>,
    /// XWayland, once started (`None` when it could not be launched).
    pub xwayland: Option<crate::xwayland::XWaylandState>,
    /// `xwayland_shell_v1` state (associates X11 windows with their Wayland surfaces).
    pub xwayland_shell_state: XWaylandShellState,
    /// The window manager of the XWayland instance that exited, kept alive so a queued X
    /// event cannot find it missing.
    pub retired_xwm: Option<smithay::xwayland::X11Wm>,
    /// How often XWayland has been restarted.
    pub xwayland_restarts: u32,
    /// The keyboard focus a layer surface took the keyboard from (a launcher, a bar's popup):
    /// where it goes back when the layer surface lets go of it, rather than to whichever window
    /// is topmost. Never a layer surface itself ([`Skarn::remember_focus_before_layer`]).
    pub focus_before_layer: Option<KeyboardFocusTarget>,
    /// The keyboard focus Smithay is setting, while it reports the change
    /// (`SeatHandler::focus_changed`); `None` the rest of the time. Smithay holds the keyboard's
    /// lock for that report, so what runs from it reads the focus from here
    /// ([`Skarn::keyboard_focus`]) instead of asking the keyboard, which would never answer.
    pub keyboard_focus_in_flight: Option<Option<KeyboardFocusTarget>>,
    /// Workspaces (see [`crate::workspace`]).
    pub workspaces: crate::workspace::WorkspaceState,
    /// The primary selection, data-control and Skarn's own selections (see [`crate::selection`]).
    pub selection: crate::selection::SelectionState,
    /// The IPC socket and its connections (see [`crate::ipc`]).
    pub ipc: crate::ipc::IpcState,
    /// The native screenshot tool (see [`crate::screenshot`]).
    pub screenshot: crate::screenshot::ScreenshotState,
    /// The synthetic-input core: sources, the gate, held keys and buttons (see
    /// [`crate::synthetic`]).
    pub synthetic: crate::synthetic::SyntheticInput,
    /// xdg-activation's global and tokens (see [`crate::activation`]).
    pub activation: crate::activation::ActivationState,
    /// wlr-foreign-toplevel-management: the taskbars' handles (see
    /// [`crate::toplevel_management`]).
    pub ftm: crate::toplevel_management::ForeignToplevelManagementState,
    /// wlr-output-power-management (see [`crate::power`]).
    pub output_power: crate::power::OutputPowerState,
    /// ext-session-lock: the session lock (see [`crate::lock`]).
    pub lock: crate::lock::LockState,
    /// keyboard-shortcuts-inhibit (see [`crate::shortcuts_inhibit`]).
    pub shortcuts_inhibit: crate::shortcuts_inhibit::ShortcutsInhibit,
    /// The `repeat = true` binding held down, if any (see [`crate::input`]).
    pub bind_repeat: crate::input::BindRepeat,
    /// ext-idle-notify, idle inhibitors and the IPC's (see [`crate::idle`]).
    pub idle: crate::idle::IdleState,
    /// wp-tearing-control (see [`crate::tearing`]).
    pub tearing_control: crate::tearing::TearingControlState,
    /// wlr-gamma-control and the outputs' gamma tables (see [`crate::gamma`]).
    pub gamma: crate::gamma::GammaState,
    /// The night light as it runs (see [`crate::night_light`]).
    pub night_light: crate::night_light::NightLight,
    /// The laptop lid (see [`crate::lid`]).
    pub lid: crate::lid::Lid,
    /// The outputs that show another output ([`crate::mirror`]).
    pub mirror: crate::mirror::MirrorState,
    /// The outputs that are shown magnified ([`crate::zoom`]).
    pub zoom: crate::zoom::ZoomState,
    /// wlr-output-management: the monitors as kanshi and its like see and arrange them.
    pub output_management: crate::output_management::OutputManagementState,
    /// The XDG autostart entries still to run (see [`crate::autostart`]).
    pub autostart: crate::autostart::Autostart,
}

/// An active pointer constraint on the surface under the pointer.
#[derive(Debug)]
pub struct ActiveConstraint {
    /// The constrained surface (the pointer's focus).
    pub surface: WlSurface,
    /// Its global origin.
    pub origin: Point<f64, Logical>,
    /// A lock (the pointer does not move) rather than a confinement.
    pub locked: bool,
    /// The region, surface-local; `None` means the whole surface.
    pub region: Option<RegionAttributes>,
}

/// A window hidden by minimize, waiting to be restored.
#[derive(Debug)]
pub struct MinimizedWindow {
    pub window: Window,
    /// Where the window was mapped (its geometry's top-left corner), in the layout of the moment
    /// it was minimized. Where it returns to is its workspace's to say (the model keeps its place
    /// relative to the workspace's output); this is what the capture and the IPC report, and
    /// where a window no workspace holds returns to.
    pub location: Point<i32, Logical>,
    /// It was fullscreen and minimized because another window took the focus (`[general]
    /// fullscreen_unfocus = "minimize"`): restoring it makes it fullscreen again.
    pub refullscreen: bool,
}

impl Skarn {
    /// Creates the compositor state, all Wayland globals and the listening socket.
    ///
    /// `WAYLAND_DISPLAY` is set in the process environment so spawned clients find the socket.
    pub fn new(
        display: Display<Skarn>,
        event_loop: &mut EventLoop<'static, Skarn>,
        backend: Backend,
    ) -> Result<Skarn, Box<dyn Error>> {
        Self::with_socket(display, event_loop, backend, None)
    }

    /// [`Skarn::new`], listening on the socket `socket_name` in `$XDG_RUNTIME_DIR` (the first
    /// free `wayland-N` when `None`); a name that is taken is an error (`skarn --headless
    /// --socket`).
    pub fn with_socket(
        display: Display<Skarn>,
        event_loop: &mut EventLoop<'static, Skarn>,
        backend: Backend,
        socket_name: Option<&str>,
    ) -> Result<Skarn, Box<dyn Error>> {
        let dh = display.handle();
        let handle = event_loop.handle();
        let loop_signal = event_loop.get_signal();
        let clock = Clock::<Monotonic>::new();
        let seat_name = backend.seat_name();

        let socket = match socket_name {
            Some(name) => ListeningSocketSource::with_name(name)?,
            None => ListeningSocketSource::new_auto()?,
        };
        let socket_name = socket.socket_name().to_string_lossy().into_owned();
        // An `accept` error (Skarn out of file descriptors, …) must not end the main loop.
        handle
            .insert_source(RetryingListener::new(socket), |stream, _, state| {
                state.accept_client(stream, ClientRole::Regular)
            })
            .map_err(|err| err.error)?;
        handle
            .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
                // SAFETY: the display is never dropped or moved out of the source; `get_mut`
                // only lends it out for the duration of this dispatch.
                let dispatched = unsafe { display.get_mut().dispatch_clients(state) };
                if let Err(err) = dispatched {
                    error!("failed to dispatch wayland clients: {err}");
                }
                Ok(PostAction::Continue)
            })
            .map_err(|err| err.error)?;
        std::env::set_var("WAYLAND_DISPLAY", &socket_name);
        info!(socket = socket_name, "listening on wayland socket");

        let compositor_state = CompositorState::new::<Self>(&dh);
        let layer_shell_state = smithay::wayland::shell::wlr_layer::WlrLayerShellState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(
            &dh,
            [
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Argb8888,
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Xrgb8888,
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Abgr8888,
                smithay::reexports::wayland_server::protocol::wl_shm::Format::Xbgr8888,
            ],
        );
        let dmabuf_state = DmabufState::new();
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let fractional_scale_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let fifo_manager_state = FifoManagerState::new::<Self>(&dh);
        let commit_timing_manager_state = CommitTimingManagerState::new::<Self>(&dh);
        let security_context_state =
            SecurityContextState::new::<Self, _>(&dh, |client| may_create_security_contexts(client_role(client)));
        RelativePointerManagerState::new::<Self>(&dh);
        // Swipes, pinches and holds of a touchpad for the client under the pointer ([`crate::gestures`]).
        smithay::wayland::pointer_gestures::PointerGesturesState::new::<Self>(&dh);
        let cursor_shape_manager_state = CursorShapeManagerState::new::<Self>(&dh);
        // Drawing tablets' tools for the clients that take them ([`crate::tablet`]).
        let tablet = crate::tablet::TabletState::new(&dh);
        let gamma = crate::gamma::GammaState::new(&dh);
        let output_management = crate::output_management::OutputManagementState::new(&dh);
        let tearing_control = crate::tearing::TearingControlState::new(&dh);
        let pointer_constraints_state = PointerConstraintsState::new::<Self>(&dh);

        // Repeat settings come from the config (defaults until it is loaded and applied through
        // `apply_input_config`).
        let config = Config::default();
        let mut seat = seat_state.new_wl_seat(&dh, seat_name.clone());
        // The layout the system is set up for; the config's replaces it in
        // `apply_input_config`, once it has been loaded.
        let keyboard_settings = crate::config::keyboard::detect();
        seat.add_keyboard(
            keyboard_settings.xkb_config(),
            config.general.repeat_delay,
            config.general.repeat_rate,
        )
        .or_else(|err| {
            warn!("cannot use the detected keyboard layout ({err}); falling back to the xkb default");
            seat.add_keyboard(
                XkbConfig::default(),
                config.general.repeat_delay,
                config.general.repeat_rate,
            )
        })
        .map_err(|err| format!("cannot initialise the keyboard: {err}"))?;
        let pointer = seat.add_pointer();

        let color_management = ColorManagementState::new::<Skarn>(&dh);
        let background_effect = BackgroundEffectState::new::<Skarn>(
            &dh,
            crate::effects::client::client_requests_allowed(&config.blur),
        );
        let xwayland_shell_state = XWaylandShellState::new::<Skarn>(&dh);
        // `xdg_toplevel_icon_v1` is implemented in tree (see `decor::toplevel_icon`), so a
        // client that frees an icon buffer early is not disconnected for it.
        dh.create_global::<Skarn, XdgToplevelIconManagerV1, _>(1, ());
        let decorations = Decorations::new(&config.decorations);
        let capture = CaptureState::new(&dh, config.capture.clients);
        let portal = PortalState::new(&dh, &config.general);
        let foreign = ForeignState::new(&dh);
        let workspaces = crate::workspace::WorkspaceState::new(&dh, &config.workspaces);
        let selection = crate::selection::SelectionState::new::<Skarn>(&dh);
        let ipc = crate::ipc::IpcState::new(config.ipc.clone());
        let screenshot = crate::screenshot::ScreenshotState::new(&config.screenshot);
        let activation = crate::activation::ActivationState::new(&dh);
        let ftm = crate::toplevel_management::new_state(&dh);
        let output_power = crate::power::OutputPowerState::new(&dh);
        let lock = crate::lock::LockState::new(&dh);
        let shortcuts_inhibit = crate::shortcuts_inhibit::ShortcutsInhibit::new(&dh);
        // A buffer of one colour, which the renderer draws as a solid (01 §14.2): nothing to keep.
        SinglePixelBufferState::new::<Self>(&dh);
        let idle = crate::idle::IdleState::new(&dh, handle.clone());

        Ok(Skarn {
            display_handle: dh,
            handle,
            loop_signal,
            running: true,
            clock,
            socket_name,
            seat_name,
            space: Space::default(),
            popups: PopupManager::default(),
            compositor_state,
            layer_shell_state,
            xdg_shell_state,
            xdg_decoration_state,
            shm_state,
            dmabuf_state,
            dmabuf_global: None,
            dmabuf_default_feedback: None,
            drm_syncobj_state: None,
            output_manager_state,
            seat_state,
            data_device_state,
            presentation_state,
            fractional_scale_state,
            viewporter_state,
            fifo_manager_state,
            commit_timing_manager_state,
            security_context_state,
            seat,
            pointer,
            cursor_status: CursorImageStatus::default_named(),
            client_cursor: CursorImageStatus::default_named(),
            decoration_cursor: None,
            ui_cursor: None,
            shell_cursor: None,
            grab_cursor: None,
            cursor_shape_manager_state,
            pointer_constraints_state,
            suppressed_keys: Vec::new(),
            release_binds: Vec::new(),
            tap_bind: None,
            dnd_icon: None,
            backend,
            config,
            effects: crate::effects::Effects::default(),
            keyboard_settings,
            binds: Vec::new(),
            switcher_binds: Vec::new(),
            snap: crate::snap::SnapState::default(),
            pointer_binds: crate::pointer_binds::compile_pointer_binds(&Config::default()),
            trigger_binds: crate::gestures::compile_trigger_binds(&Config::default()),
            gestures: Default::default(),
            on_top_any: false,
            ime: Default::default(),
            touch: Default::default(),
            tablet,
            gamma,
            tearing_control,
            cursor_selection: (None, None),
            children: Vec::new(),
            color_management,
            background_effect,
            decorations,
            capture,
            portal,
            gtk_button_layout: None,
            no_screencast_apps: Default::default(),
            scroll_factors: Default::default(),
            panel: crate::panel::Panel::default(),
            ui: Ui::default(),
            foreign,
            minimized: Vec::new(),
            // The in-process harnesses read pixels the moment a window shows: they start without
            // animations (the e2e config does the same, `SessionBuilder::animations` opts in).
            anim: crate::anim::Anim::new(crate::anim::AnimConfig {
                enabled: !cfg!(test),
                ..crate::anim::AnimConfig::default()
            }),
            last_titlebar_click: None,
            decoration_hover: None,
            interactive: None,
            xwayland: None,
            xwayland_shell_state,
            retired_xwm: None,
            xwayland_restarts: 0,
            focus_before_layer: None,
            keyboard_focus_in_flight: None,
            workspaces,
            selection,
            ipc,
            screenshot,
            synthetic: Default::default(),
            activation,
            ftm,
            output_power,
            lock,
            shortcuts_inhibit,
            bind_repeat: Default::default(),
            idle,
            night_light: crate::night_light::NightLight::default(),
            lid: crate::lid::Lid::default(),
            mirror: crate::mirror::MirrorState::default(),
            zoom: crate::zoom::ZoomState::default(),
            output_management,
            autostart: crate::autostart::Autostart::default(),
        })
    }

    /// The window whose toplevel surface is `surface` (mapped, on a hidden workspace or
    /// minimized).
    pub fn window_for_surface(&self, surface: &WlSurface) -> Option<Window> {
        self.managed_windows()
            .find(|window| window.wl_surface().as_deref() == Some(surface))
            .cloned()
    }

    /// The window owning `surface` (which may be a subsurface or popup of the toplevel).
    pub fn window_for_surface_tree(&self, surface: &WlSurface) -> Option<Window> {
        let root = root_surface(surface);
        self.window_for_surface(&root).or_else(|| {
            self.popups.find_popup(surface).and_then(|popup| {
                smithay::desktop::find_popup_root_surface(&popup)
                    .ok()
                    .and_then(|root| self.window_for_surface(&root))
            })
        })
    }

    /// The surface under `pos` (global logical coordinates) and its origin.
    ///
    /// A fullscreen window on the output under the pointer wins over everything else.
    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        match self.pointer_target(pos) {
            Some(crate::decor::PointerTarget::Surface(surface, origin)) => Some((surface, origin)),
            // A decoration on top of a lower window's surface: the compositor takes the pointer.
            // The panel's surfaces are Skarn's: no client under them has the pointer.
            Some(crate::decor::PointerTarget::Decoration(..) | crate::decor::PointerTarget::Shell(_)) | None => None,
        }
    }

    /// Recomputes [`Skarn::cursor_status`] from the client's cursor and the UI, panel and
    /// decoration overrides and repaints when it changed.
    pub fn refresh_cursor_status(&mut self) {
        let effective = match self
            .ui_cursor
            .or(self.grab_cursor)
            .or(self.shell_cursor)
            .or(self.decoration_cursor)
        {
            // A finger points without one ([`crate::touch`]).
            _ if self.touch.hides_cursor => CursorImageStatus::Hidden,
            Some(icon) => CursorImageStatus::Named(icon),
            None => self.client_cursor.clone(),
        };
        if effective != self.cursor_status {
            self.cursor_status = effective;
            self.schedule_repaint_all();
        }
    }

    /// The global origin of `surface` if it is the surface under the pointer.
    fn pointer_surface_origin(&self, surface: &WlSurface) -> Option<Point<f64, Logical>> {
        match self.pointer_target(self.pointer.current_location()) {
            Some(crate::decor::PointerTarget::Surface(under, origin)) if under == *surface => Some(origin),
            _ => None,
        }
    }

    /// Activates a pending pointer constraint of `surface` (the pointer's focus) when the
    /// pointer at `location` is inside its region; Smithay deactivates it again when the
    /// focus leaves the surface.
    pub fn activate_pointer_constraint(&mut self, surface: &WlSurface, location: Point<f64, Logical>) {
        // Only the surface holding the pointer focus may be constrained: during a grab that
        // cleared the focus (window move, drag and drop) the surface under the pointer is
        // not focused and must not be told it is locked.
        if self.pointer.current_focus().as_ref() != Some(surface) {
            return;
        }
        // A fullscreen window that does not cover its output is not the one being played.
        if self
            .window_for_surface_tree(surface)
            .is_some_and(|window| self.is_uncovered_fullscreen(&window))
        {
            return;
        }
        let Some(origin) = self.pointer_surface_origin(surface) else {
            return;
        };
        let local = (location - origin).to_i32_round::<i32>();
        let pointer = self.pointer.clone();
        let activated = with_pointer_constraint(surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return false;
            };
            if constraint.is_active() || !constraint.region().map(|region| region.contains(local)).unwrap_or(true) {
                return false;
            }
            constraint.activate();
            true
        });
        if activated {
            debug!("pointer constraint activated");
        }
    }

    /// The active pointer constraint of the pointer's focus, if any.
    pub fn active_pointer_constraint(&self) -> Option<ActiveConstraint> {
        let surface = self.pointer.current_focus()?;
        let origin = self.pointer_surface_origin(&surface)?;
        with_pointer_constraint(&surface, &self.pointer, |constraint| {
            let constraint = constraint.filter(|constraint| constraint.is_active())?;
            Some(ActiveConstraint {
                surface: surface.clone(),
                origin,
                locked: matches!(*constraint, PointerConstraint::Locked(_)),
                region: constraint.region().cloned(),
            })
        })
    }

    /// Gives the keyboard focus to `window` and raises it with its family: its transient parents
    /// and children come up with it, each child above its parent and `window` above its siblings
    /// ([`crate::window::family_raise_order`]). When `window` has a modal child on screen (a
    /// portal file chooser), the keyboard focus goes to that child instead, which comes out on
    /// top ([`Skarn::modal_target`]): clicking the parent of a modal dialog raises both and leaves
    /// the keys in the dialog, while the click itself still reaches the parent.
    pub fn focus_window(&mut self, window: &Window, serial: Serial) {
        // X11 menus and tooltips manage their own focus; the compositor never takes it away
        // from the window that opened them.
        if crate::window::is_override_redirect(window) {
            return;
        }
        // While the session is locked the lock surface keeps the keyboard; the window gets it at
        // unlock.
        if self.lock_keeps_keyboard(Some(KeyboardFocusTarget::Window(window.clone()))) {
            return;
        }
        let target = self.modal_target(window);
        if target != *window {
            debug!(
                dialog = crate::window::title(&target),
                "the keyboard focus goes to a modal dialog"
            );
        }
        // Chosen: it counts as focused after every other window from here on, also when the
        // keyboard has it already, which is what a fullscreen window covering its output or
        // not goes by ([`crate::covering`]).
        crate::window::stamp_focus(&target, self.clock.now().into());
        let stack: Vec<Window> = self.space.elements().cloned().collect();
        let family = crate::window::family_raise_order(&stack, &target, crate::window::transient_parent_window);
        for member in &family {
            self.space.raise_element(member, false);
        }
        // A special workspace shown over the window's output stays on top (01 W16).
        self.raise_special_over(&target);
        self.activate_only(&target);
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.set_focus(self, Some(KeyboardFocusTarget::Window(target)), serial);
        }
        for element in self.space.elements() {
            // A toplevel that has not committed yet gets its initial configure from the
            // commit handler, in reply to its first commit as xdg-shell requires.
            crate::window::send_configure(element, false);
        }
        for member in &family {
            self.raise_x11_window(member);
        }
        self.schedule_repaint_all();
    }

    /// Moves the keyboard focus to the topmost remaining window (or clears it).
    /// Gives the keyboard back to the topmost window when whatever held it is gone (a client
    /// that crashed with the focus, a layer surface whose output was unplugged). Called once
    /// per loop turn, next to the space and layer-map cleanups.
    ///
    /// A layer surface that cannot take the keyboard but has it (a popup grab rooted on a bar
    /// ended) gives it back to what it was taken from ([`Skarn::focus_back_from_layer`]).
    ///
    /// When a window under a modal dialog has the keyboard, the dialog gets it, as focusing the
    /// window would give it ([`Skarn::focus_window`]): a menu's grab that ends hands the focus
    /// straight back to the menu's window, and so does one that was up when the dialog mapped.
    pub fn refresh_focus(&mut self) {
        // The lock hands the keyboard to its surfaces itself (`lock_refresh`).
        if self.is_locked() {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let serial = || smithay::utils::SERIAL_COUNTER.next_serial();
        match keyboard.current_focus() {
            Some(focus) if !focus.alive() => self.refocus_topmost(serial()),
            Some(KeyboardFocusTarget::Window(window))
                if !self.keyboard_held() && self.modal_dialog(&window).is_some() =>
            {
                self.focus_window(&window, serial())
            }
            // A menu of a bar that does not take the keyboard (`none`) was closed: Smithay handed
            // the keyboard back to the bar, the root of the grab, which must not have it.
            Some(KeyboardFocusTarget::Layer(layer))
                if !self.keyboard_held() && !layer.can_receive_keyboard_focus() =>
            {
                self.focus_back_from_layer(serial())
            }
            _ => {}
        }
    }

    pub fn refocus_topmost(&mut self, serial: Serial) {
        // The lock surface keeps the keyboard; the topmost window at unlock gets it then.
        if self.lock_keeps_keyboard(None) {
            return;
        }
        // A launcher or lock screen holding the keyboard keeps it: it is above the windows
        // and asked for exclusive interactivity.
        if let Some(layer) = self.exclusive_layer() {
            self.focus_layer(&layer, serial);
            return;
        }
        // Menus and tooltips (override-redirect windows) never take the keyboard focus, so
        // they must not be picked here either: the focus would silently stay where it was.
        // What the focused output shows comes first: its special workspace, then its active one
        // (01 §3.10), then anything on screen.
        let shown = self.focused_output_workspaces();
        let topmost = shown
            .iter()
            .rev()
            .find_map(|id| self.topmost_window_of(Some(*id)))
            .or_else(|| self.topmost_window_of(None));
        match topmost {
            Some(window) => self.focus_window(&window, serial),
            None => {
                if let Some(keyboard) = self.seat.get_keyboard() {
                    let had_focus = keyboard.current_focus().is_some();
                    keyboard.set_focus(self, None, serial);
                    // Smithay reports a new focus through `SeatHandler::focus_changed`, but not
                    // a cleared one.
                    if had_focus {
                        self.on_focus_changed(None);
                    }
                }
            }
        }
    }

    /// Moves the pointer to `location` (global logical coordinates, kept on the outputs as
    /// input keeps it, [`Skarn::clamp_to_outputs`]) with a synthetic motion: pointer focus, the
    /// hovered decoration and the cursor follow, as if the user had moved there. A grab in
    /// progress gets the motion, as it would a real one. Used where the compositor decides where
    /// the pointer goes (focusing an output, the IPC's `warp_pointer`).
    pub fn warp_pointer(&mut self, location: Point<f64, Logical>) {
        let location = self.clamp_to_outputs(location);
        let pointer = self.pointer.clone();
        let under = self.pointer_focus_under(location);
        let over_surface = under.is_some();
        let focus_surface = under.as_ref().map(|(surface, _)| surface.clone());
        let motion = smithay::input::pointer::MotionEvent {
            location,
            serial: smithay::utils::SERIAL_COUNTER.next_serial(),
            time: smithay::backend::input::InputTime::from_millis(self.clock.now().as_millis()),
        };
        pointer.motion(self, under, &motion);
        pointer.frame(self);
        if let Some(surface) = focus_surface {
            self.activate_pointer_constraint(&surface, location);
        }
        self.update_decoration_hover(location, over_surface);
        self.refresh_cursor_status();
        self.workspace_pointer_moved();
        self.schedule_repaint_all();
    }

    /// Delivers a synthetic motion at the pointer's current location, so that pointer focus and
    /// the hovered decoration follow a change under a pointer that did not move (windows shown
    /// or hidden with their workspace, the session locked or unlocked).
    pub fn refresh_pointer_focus(&mut self) {
        self.warp_pointer(self.pointer.current_location());
    }

    /// Releases commit-timing barriers that fall before `frame_target` for every surface shown
    /// on `output`, and returns the earliest deadline that is still pending (so the backend can
    /// schedule a repaint for it even when nothing else changes).
    pub fn pre_repaint(&mut self, output: &Output, frame_target: Time<Monotonic>) -> Option<Time<Monotonic>> {
        let mut clients: HashMap<ClientId, Client> = HashMap::new();
        let mut next_deadline: Option<Time<Monotonic>> = None;
        let mut visit = |surface: &WlSurface, states: &SurfaceData| {
            let Some(mut commit_timer) = states
                .data_map
                .get::<CommitTimerBarrierStateUserData>()
                .and_then(|timer| timer.lock().ok())
            else {
                return;
            };
            if commit_timer.signal_until(frame_target) {
                if let Some(client) = surface.client() {
                    clients.insert(client.id(), client);
                }
            }
            if let Some(deadline) = commit_timer.next_deadline() {
                let deadline: Time<Monotonic> = deadline.into();
                next_deadline = Some(match next_deadline {
                    Some(current) if current <= deadline => current,
                    _ => deadline,
                });
            }
        };

        for window in self.space.elements() {
            window.with_surfaces(&mut visit);
        }
        for layered in self.space.outputs() {
            for layer in smithay::desktop::layer_map_for_output(layered).layers() {
                layer.with_surfaces(&mut visit);
            }
        }
        // The lock surface the output shows while the session is locked.
        if let Some(surface) = crate::lock::lock_view(output).and_then(|view| view.surface) {
            with_surfaces_surface_tree(&surface, &mut visit);
        }
        if let CursorImageStatus::Surface(ref surface) = self.cursor_status {
            with_surfaces_surface_tree(surface, &mut visit);
        }
        if let Some(icon) = self.dnd_icon.as_ref() {
            with_surfaces_surface_tree(&icon.surface, &mut visit);
        }

        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            self.client_compositor_state(&client).blocker_cleared(self, &dh);
        }
        next_deadline
    }

    /// Sends frame callbacks, dmabuf feedback and fractional scale hints after a frame of
    /// `output` was rendered, and releases fifo barriers.
    pub fn post_repaint(
        &mut self,
        output: &Output,
        time: impl Into<Duration>,
        dmabuf_feedback: Option<crate::backend::surface::SurfaceDmabufFeedback>,
        states: &RenderElementStates,
    ) {
        let time = time.into();
        let throttle = Some(Duration::from_secs(1));
        let mut clients: HashMap<ClientId, Client> = HashMap::new();

        let mut visit = |surface: &WlSurface, surface_states: &SurfaceData| {
            let primary_scanout_output = surface_primary_scanout_output(surface, surface_states);
            if let Some(scanout_output) = primary_scanout_output.as_ref() {
                with_fractional_scale(surface_states, |fractional_scale| {
                    fractional_scale.set_preferred_scale(scanout_output.current_scale().fractional_scale());
                });
            }
            if primary_scanout_output
                .as_ref()
                .map(|scanout_output| scanout_output == output)
                .unwrap_or(true)
            {
                let barrier = surface_states
                    .cached_state
                    .get::<FifoBarrierCachedState>()
                    .current()
                    .barrier
                    .take();
                if let Some(barrier) = barrier {
                    barrier.signal();
                    if let Some(client) = surface.client() {
                        clients.insert(client.id(), client);
                    }
                }
            }
        };

        for window in self.space.elements() {
            window.with_surfaces(&mut visit);
            if self.space.outputs_for_element(window).contains(output) {
                window.send_frame(output, time, throttle, surface_primary_scanout_output);
                if let Some(feedback) = dmabuf_feedback.as_ref() {
                    window.send_dmabuf_feedback(output, surface_primary_scanout_output, |surface, _| {
                        select_dmabuf_feedback(surface, states, &feedback.render_feedback, &feedback.scanout_feedback)
                    });
                }
            }
        }
        // Panels, launchers and the wallpaper: without their frame callbacks a bar stops
        // drawing after its first frame.
        for layer in smithay::desktop::layer_map_for_output(output).layers() {
            layer.with_surfaces(&mut visit);
            layer.send_frame(output, time, throttle, surface_primary_scanout_output);
            if let Some(feedback) = dmabuf_feedback.as_ref() {
                layer.send_dmabuf_feedback(output, surface_primary_scanout_output, |surface, _| {
                    select_dmabuf_feedback(surface, states, &feedback.render_feedback, &feedback.scanout_feedback)
                });
            }
        }
        // The output's lock surface, while the session is locked: a lock screen that gets no
        // frame callbacks stops drawing (its password field, its clock).
        if let Some(surface) = crate::lock::lock_view(output).and_then(|view| view.surface) {
            with_surfaces_surface_tree(&surface, &mut visit);
            smithay::desktop::utils::send_frames_surface_tree(
                &surface,
                output,
                time,
                throttle,
                surface_primary_scanout_output,
            );
            if let Some(feedback) = dmabuf_feedback.as_ref() {
                smithay::desktop::utils::send_dmabuf_feedback_surface_tree(
                    &surface,
                    output,
                    surface_primary_scanout_output,
                    |surface, _| {
                        select_dmabuf_feedback(surface, states, &feedback.render_feedback, &feedback.scanout_feedback)
                    },
                );
            }
        }
        if let CursorImageStatus::Surface(ref surface) = self.cursor_status {
            with_surfaces_surface_tree(surface, &mut visit);
            smithay::desktop::utils::send_frames_surface_tree(
                surface,
                output,
                time,
                throttle,
                surface_primary_scanout_output,
            );
        }
        if let Some(icon) = self.dnd_icon.as_ref() {
            with_surfaces_surface_tree(&icon.surface, &mut visit);
            smithay::desktop::utils::send_frames_surface_tree(
                &icon.surface,
                output,
                time,
                throttle,
                surface_primary_scanout_output,
            );
        }

        let dh = self.display_handle.clone();
        for client in clients.into_values() {
            self.client_compositor_state(&client).blocker_cleared(self, &dh);
        }
    }

}

/// Records on every surface which output shows most of it (for frame callbacks and
/// fractional scale), based on the render states of the frame just rendered on `output`.
pub fn update_primary_scanout_output(
    space: &Space<Window>,
    output: &Output,
    cursor_status: &CursorImageStatus,
    dnd_icon: Option<&DndIcon>,
    states: &RenderElementStates,
) {
    let update = |surface: &WlSurface, surface_states: &SurfaceData| {
        update_surface_primary_scanout_output(
            surface,
            output,
            surface_states,
            None,
            states,
            default_primary_scanout_output_compare,
        );
    };
    for window in space.elements() {
        window.with_surfaces(update);
    }
    for layer in smithay::desktop::layer_map_for_output(output).layers() {
        layer.with_surfaces(update);
    }
    if let Some(surface) = crate::lock::lock_view(output).and_then(|view| view.surface) {
        with_surfaces_surface_tree(&surface, update);
    }
    if let CursorImageStatus::Surface(surface) = cursor_status {
        with_surfaces_surface_tree(surface, update);
    }
    if let Some(icon) = dnd_icon {
        with_surfaces_surface_tree(&icon.surface, update);
    }
}

/// Collects the presentation feedback callbacks of all surfaces shown on `output`.
pub fn take_presentation_feedback(
    space: &Space<Window>,
    output: &Output,
    cursor_status: &CursorImageStatus,
    states: &RenderElementStates,
) -> OutputPresentationFeedback {
    let mut feedback = OutputPresentationFeedback::new(output);
    for window in space.elements() {
        if space.outputs_for_element(window).contains(output) {
            window.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, |surface, _| {
                surface_presentation_feedback_flags_from_states(surface, None, states)
            });
        }
    }
    for layer in smithay::desktop::layer_map_for_output(output).layers() {
        layer.take_presentation_feedback(&mut feedback, surface_primary_scanout_output, |surface, _| {
            surface_presentation_feedback_flags_from_states(surface, None, states)
        });
    }
    if let Some(surface) = crate::lock::lock_view(output).and_then(|view| view.surface) {
        smithay::desktop::utils::take_presentation_feedback_surface_tree(
            &surface,
            &mut feedback,
            surface_primary_scanout_output,
            |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
        );
    }
    if let CursorImageStatus::Surface(surface) = cursor_status {
        smithay::desktop::utils::take_presentation_feedback_surface_tree(
            surface,
            &mut feedback,
            surface_primary_scanout_output,
            |surface, _| surface_presentation_feedback_flags_from_states(surface, None, states),
        );
    }
    feedback
}

/// Walks up the subsurface tree to the root surface.
pub fn root_surface(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

// ---------------------------------------------------------------------------------------------
// wl_compositor / wl_buffer / wl_shm
// ---------------------------------------------------------------------------------------------

impl CompositorHandler for Skarn {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        // XWayland connects with its own client data, which carries the scale that maps X11
        // pixels to logical coordinates (see `crate::xwayland`).
        if let Some(state) = client.get_data::<XWaylandClientData>() {
            return &state.compositor_state;
        }
        match client.get_data::<ClientState>() {
            Some(state) => &state.compositor_state,
            // Every client is inserted with a `ClientState`; a client without one cannot exist.
            None => unreachable!("wayland client without ClientState"),
        }
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        // First, before any role exists: a role's checks, which Smithay adds with the role, must
        // not run for a commit after the role's object was destroyed (see `crate::dead_roles`).
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| state.dead_role_pre_commit(surface));
        add_post_commit_hook::<Self, _>(surface, |state, _dh, surface| state.dead_role_post_commit(surface));
        // A commit with a commit-timing timestamp is held by a barrier that only a render
        // releases (`pre_repaint`), and a held commit never reaches `commit`, which is what asks
        // for that render: ask now, or the commit waits for whatever repaints next (a client that
        // times its frames, Mesa's EGL on Wayland, stalls until the pointer moves). This hook runs
        // before Smithay's, which takes the timestamp; the render runs after both.
        add_pre_commit_hook::<Self, _>(surface, |state, _dh, surface| {
            let timed = with_states(surface, |states| {
                states
                    .data_map
                    .get::<CommitTimerStateUserData>()
                    .is_some_and(|timer| timer.borrow().timestamp.is_some())
            });
            if timed {
                state.schedule_repaint_for_surface(surface);
            }
        });
        // Explicit sync: delay applying a commit until the buffer's acquire point signalled.
        // Buffers without an acquire point fall back to the dma-buf's implicit fences (which do
        // nothing on NVIDIA, see docs/ARCHITECTURE.md).
        add_pre_commit_hook::<Self, _>(surface, move |state, _dh, surface| {
            let mut acquire_point = None;
            let dmabuf = with_states(surface, |states| {
                acquire_point.clone_from(
                    &states
                        .cached_state
                        .get::<DrmSyncobjCachedState>()
                        .pending()
                        .acquire_point,
                );
                states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .pending()
                    .buffer
                    .as_ref()
                    .and_then(|assignment| match assignment {
                        BufferAssignment::NewBuffer(buffer) => get_dmabuf(buffer).cloned().ok(),
                        BufferAssignment::Removed => None,
                    })
            });
            let Some(dmabuf) = dmabuf else {
                return;
            };
            let Some(client) = surface.client() else {
                return;
            };

            if let Some(acquire_point) = acquire_point {
                match acquire_point.generate_blocker() {
                    Ok((blocker, source)) => {
                        let client = client.clone();
                        let inserted = state.handle.insert_source(source, move |_, _, data| {
                            let dh = data.display_handle.clone();
                            data.client_compositor_state(&client).blocker_cleared(data, &dh);
                            Ok(())
                        });
                        match inserted {
                            Ok(_) => {
                                add_blocker(surface, blocker);
                                return;
                            }
                            Err(err) => warn!("failed to register the acquire point source: {err}"),
                        }
                    }
                    Err(err) => warn!("failed to create an acquire point blocker: {err}"),
                }
            }

            if let Ok((blocker, source)) = dmabuf.generate_blocker(Interest::READ) {
                let inserted = state.handle.insert_source(source, move |_, _, data| {
                    let dh = data.display_handle.clone();
                    data.client_compositor_state(&client).blocker_cleared(data, &dh);
                    Ok(())
                });
                match inserted {
                    Ok(_) => add_blocker(surface, blocker),
                    Err(err) => warn!("failed to register the dmabuf readiness source: {err}"),
                }
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        // Double-buffered colour-management state (image description) becomes current now.
        if ColorManagementState::commit_surface(surface) {
            ColorManagementHandler::surface_color_changed(self, surface);
        }
        // Likewise the blur region a client asked for (`ext-background-effect-v1`, KDE's blur).
        if BackgroundEffectState::commit_surface(surface) {
            self.on_client_blur_changed(surface);
        }
        // Captures of the client's windows may have something new to show (a window, its popups
        // or its subsurfaces; for XWayland, any X11 window).
        if let Some(client) = surface.client() {
            self.capture.client_committed(&client.id());
        }

        if !is_sync_subsurface(surface) {
            let root = root_surface(surface);
            if let Some(window) = self.window_for_surface(&root) {
                window.on_commit();
                if &root == surface {
                    // A first buffer lists the window, a null buffer takes it off the list.
                    self.capture.toplevel_committed(&window);
                    let buffer_offset = with_states(surface, |states| {
                        states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take()
                    });
                    // A zero offset (Qt sends one with its frames) moves nothing; and a real one
                    // must not raise the window: `map_window` puts it on top of the stack, so a
                    // window behind others that repainted (a hover highlight) was drawn in front
                    // of them without being activated.
                    if let Some(offset) = buffer_offset.filter(|offset| *offset != Point::default()) {
                        if let Some(location) = self.space.element_location(&window) {
                            let stack: Vec<Window> = self.space.elements().cloned().collect();
                            let above: Vec<Window> = stack
                                .iter()
                                .skip_while(|other| **other != window)
                                .skip(1)
                                .cloned()
                                .collect();
                            self.map_window(&window, location + offset, false);
                            // Back where it was in the stack: what was above it is raised again,
                            // in order.
                            for other in &above {
                                self.space.raise_element(other, false);
                            }
                            // An X client has to be told where it ended up.
                            self.configure_x11_from_space(&window);
                        }
                    }
                }
            }
        }

        self.popups.commit(surface);

        // The client's cursor surface, whether or not a decoration override shows right now.
        if matches!(&self.client_cursor, CursorImageStatus::Surface(cursor) if cursor == surface) {
            with_states(surface, |states| {
                let attributes = states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|attrs| attrs.lock().ok());
                if let Some(mut attributes) = attributes {
                    let buffer_delta = states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .current()
                        .buffer_delta
                        .take();
                    if let Some(delta) = buffer_delta {
                        attributes.hotspot -= delta;
                    }
                }
            });
        }

        if let Some(icon) = self.dnd_icon.as_mut().filter(|icon| &icon.surface == surface) {
            let buffer_delta = with_states(&icon.surface, |states| {
                states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .buffer_delta
                    .take()
                    .unwrap_or_default()
            });
            icon.offset += buffer_delta;
        }

        crate::shell::handle_commit(self, surface);
        self.schedule_repaint_for_surface(surface);
    }

    fn destroyed(&mut self, surface: &WlSurface) {
        // A destroyed surface (a subsurface, a popup's, an X11 window's) disappears without a
        // commit of its parent: captures of its client's windows are looked at again.
        if let Some(client) = surface.client() {
            self.capture.client_committed(&client.id());
        }
    }
}

impl BufferHandler for Skarn {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for Skarn {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

crate::dispatch::delegate_compositor!(Skarn);
crate::dispatch::delegate_shm!(Skarn);
crate::dispatch::delegate_single_pixel_buffer!(Skarn);

// ---------------------------------------------------------------------------------------------
// dma-buf / explicit sync
// ---------------------------------------------------------------------------------------------

impl DmabufHandler for Skarn {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        let Some((renderer, render_node)) = self.backend.primary_renderer_mut() else {
            warn!("dmabuf import requested before the renderer exists");
            notifier.failed();
            return;
        };
        match renderer.import_dmabuf(&dmabuf, None) {
            Ok(_) => {
                // Marks the buffer as importable on the render node, which is what the
                // framebuffer exporter checks before putting a client buffer on a plane.
                dmabuf.set_node(render_node);
                if let Err(err) = notifier.successful::<Skarn>() {
                    debug!("dmabuf import succeeded but the client is gone: {err}");
                }
            }
            Err(err) => {
                // Rejecting tells the client its buffer is unusable; for `create_immed` that
                // is a protocol error, so it also kills the client.
                warn!(?dmabuf, "rejecting client dmabuf: {err}");
                notifier.failed();
            }
        }
    }
}
crate::dispatch::delegate_dmabuf!(Skarn);

impl DrmSyncobjHandler for Skarn {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.drm_syncobj_state.as_mut()
    }
}
crate::dispatch::delegate_drm_syncobj!(Skarn);

// ---------------------------------------------------------------------------------------------
// seat / selection
// ---------------------------------------------------------------------------------------------

impl SeatHandler for Skarn {
    type KeyboardFocus = KeyboardFocusTarget;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Skarn> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&KeyboardFocusTarget>) {
        // Smithay holds the keyboard's lock until this returns: what runs from here learns the
        // focus from `keyboard_focus`, and whatever would move it again waits for the loop
        // (`defer_while_keyboard_busy`). Asking the keyboard would wait for that lock forever.
        self.keyboard_focus_in_flight = Some(focused.cloned());
        let dh = &self.display_handle;
        let client = focused
            .and_then(|target| target.surface())
            .and_then(|surface| dh.get_client(surface.id()).ok());
        crate::selection::set_selection_focus(dh, seat, client);
        // A window with the keyboard is the active window: its focus stamp orders it first.
        if let Some(KeyboardFocusTarget::Window(window)) = focused {
            crate::window::stamp_focus(window, self.clock.now().into());
        }
        // While the session is locked only a lock surface may have the keyboard.
        self.lock_focus_changed(focused);
        self.on_focus_changed(focused);
        self.keyboard_focus_in_flight = None;
    }

    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) {
        self.client_cursor = image;
        self.refresh_cursor_status();
    }

    fn led_state_changed(&mut self, _seat: &Seat<Self>, led_state: LedState) {
        self.backend.update_led_state(led_state);
    }
}
crate::dispatch::delegate_seat!(Skarn);

impl DataDeviceHandler for Skarn {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl WaylandDndGrabHandler for Skarn {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.show_dnd_icon(icon);
        let dh = self.display_handle.clone();
        match type_ {
            GrabType::Pointer => {
                let Some((pointer, start_data)) = seat.get_pointer().and_then(|p| Some((p.clone(), p.grab_start_data()?)))
                else {
                    source.cancel();
                    return;
                };
                pointer.set_grab(self, DnDGrab::new_pointer(&dh, start_data, source, seat), serial, Focus::Keep);
            }
            GrabType::Touch => {
                let Some((touch, start_data)) = seat.get_touch().and_then(|t| Some((t.clone(), t.grab_start_data()?)))
                else {
                    source.cancel();
                    return;
                };
                // The icon is drawn at the pointer, which goes where the finger is and with it
                // ([`Skarn::touch_motion`]); a finger has no hotspot.
                if let Some(icon) = self.dnd_icon.as_mut() {
                    icon.offset = Point::default();
                }
                let pointer = self.pointer.clone();
                if !pointer.is_grabbed() {
                    let motion = smithay::input::pointer::MotionEvent {
                        location: start_data.location,
                        serial: smithay::utils::SERIAL_COUNTER.next_serial(),
                        time: smithay::backend::input::InputTime::from_millis(self.clock.now().as_millis()),
                    };
                    pointer.motion(self, None, &motion);
                    pointer.frame(self);
                }
                touch.set_grab(self, DnDGrab::new_touch(&dh, start_data, source, seat), serial);
            }
        }
    }
}

impl Skarn {
    /// Draws a drag's icon at the pointer, offset by the cursor's hotspot.
    fn show_dnd_icon(&mut self, icon: Option<WlSurface>) {
        // No client surface is drawn over Skarn's dialogs, and the dialogs cancel the drag as
        // soon as they take the pointer back (`Skarn::ui_apply`).
        if self.ui.is_modal() {
            return;
        }
        // Nor over the lock screen.
        if self.is_locked() {
            return;
        }
        let offset = if let CursorImageStatus::Surface(ref surface) = self.client_cursor {
            with_states(surface, |states| {
                states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|attrs| attrs.lock().ok().map(|attrs| attrs.hotspot))
                    .map(|hotspot| Point::from((-hotspot.x, -hotspot.y)))
                    .unwrap_or_default()
            })
        } else {
            Point::default()
        };
        self.dnd_icon = icon.map(|surface| DndIcon { surface, offset });
        self.schedule_repaint_all();
    }

    fn hide_dnd_icon(&mut self) {
        self.dnd_icon = None;
        self.schedule_repaint_all();
    }
}

impl DndGrabHandler for Skarn {
    fn dropped(&mut self, _target: Option<DndTarget<'_, Self>>, _validated: bool, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.hide_dnd_icon();
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.hide_dnd_icon();
    }
}

crate::dispatch::delegate_relative_pointer!(Skarn);
crate::dispatch::delegate_pointer_gestures!(Skarn);
// (`wp_cursor_shape_v1` also serves tablet tools: [`crate::tablet`].)
crate::dispatch::delegate_cursor_shape!(Skarn);

impl PointerConstraintsHandler for Skarn {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        // A constraint on the surface that already has the pointer takes effect at once;
        // otherwise the next motion into the surface activates it.
        if pointer.current_focus().as_ref() == Some(surface) {
            let location = pointer.current_location();
            self.activate_pointer_constraint(surface, location);
        }
    }

    fn cursor_position_hint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>, location: Point<f64, Logical>) {
        // A locked client says where it drew its own cursor: warp there so the pointer is
        // at the right place once the lock ends.
        if pointer.current_focus().as_ref() != Some(surface) {
            return;
        }
        let locked = with_pointer_constraint(surface, pointer, |constraint| {
            constraint
                .map(|constraint| constraint.is_active() && matches!(*constraint, PointerConstraint::Locked(_)))
                .unwrap_or(false)
        });
        if !locked {
            return;
        }
        if let Some(origin) = self.pointer_surface_origin(surface) {
            let target = self.clamp_to_outputs(origin + location);
            // A hint outside the surface (a game's bug, or exactly on the far edge) would
            // make the next motion leave the surface and break the lock: ignore it.
            let on_surface = matches!(
                self.pointer_target(target),
                Some(crate::decor::PointerTarget::Surface(under, _)) if under == *surface
            );
            let in_region = with_pointer_constraint(surface, pointer, |constraint| {
                constraint
                    .and_then(|constraint| constraint.region().map(|region| region.contains((target - origin).to_i32_round::<i32>())))
                    .unwrap_or(true)
            });
            if !on_surface || !in_region {
                debug!("ignoring a cursor position hint outside the locked surface");
                return;
            }
            pointer.set_location(target);
            self.schedule_repaint_all();
        }
    }
}
crate::dispatch::delegate_pointer_constraints!(Skarn);

// ---------------------------------------------------------------------------------------------
// outputs / presentation / scaling / viewporter / fifo / commit timing
// ---------------------------------------------------------------------------------------------

impl OutputHandler for Skarn {
    fn output_bound(&mut self, output: Output, wl_output: WlOutput) {
        self.on_output_bound(&output, &wl_output);
    }
}
crate::dispatch::delegate_output!(Skarn);
crate::dispatch::delegate_presentation!(Skarn);
crate::dispatch::delegate_viewporter!(Skarn);
crate::dispatch::delegate_fifo!(Skarn);
crate::dispatch::delegate_commit_timing!(Skarn);

impl FractionalScaleHandler for Skarn {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        // Prefer the output the surface (or its root) is scanned out on, then the output of the
        // toplevel it belongs to, then the first output.
        let root = root_surface(&surface);
        with_states(&surface, |states| {
            let output = surface_primary_scanout_output(&surface, states)
                .or_else(|| {
                    if root != surface {
                        with_states(&root, |root_states| surface_primary_scanout_output(&root, root_states))
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    self.window_for_surface(&root)
                        .and_then(|window| self.space.outputs_for_element(&window).first().cloned())
                })
                .or_else(|| self.space.outputs().next().cloned());
            if let Some(output) = output {
                with_fractional_scale(states, |fractional_scale| {
                    fractional_scale.set_preferred_scale(output.current_scale().fractional_scale());
                });
            }
        });
    }
}
crate::dispatch::delegate_fractional_scale!(Skarn);

impl ColorManagementHandler for Skarn {
    fn color_management_state(&mut self) -> &mut ColorManagementState {
        &mut self.color_management
    }

    fn output_color_state(&self, output: &Output) -> OutputColorState {
        self.backend.output_color_state(output)
    }

    /// The output the surface was last scanned out on; while it is unmapped or briefly
    /// occluded (no primary scanout output) the first output of the window it belongs to, so a
    /// client is not told "SDR" on an HDR output just because a popup covered it for a frame.
    fn preferred_output(&self, surface: &WlSurface) -> Option<Output> {
        with_states(surface, |states| surface_primary_scanout_output(surface, states)).or_else(|| {
            self.window_for_surface_tree(surface)
                .and_then(|window| self.space.outputs_for_element(&window).into_iter().next())
        })
    }

    fn surface_color_changed(&mut self, surface: &WlSurface) {
        // The element's commit counter does not change with its description, so the damage
        // tracker would keep the old conversion: force a full redraw of the outputs showing it.
        self.reset_buffers_for_surface(surface);
        self.schedule_repaint_for_surface(surface);
    }
}
crate::delegate_color_management!(Skarn);

impl BackgroundEffectHandler for Skarn {
    fn background_effect_state(&mut self) -> &mut BackgroundEffectState {
        &mut self.background_effect
    }
}
crate::delegate_background_effect!(Skarn);
