//! The object model (02 §7): what queries return and events carry.
//!
//! Every object is plain data. Coordinates are global logical pixels (the space's coordinate
//! system); times are CLOCK_MONOTONIC milliseconds (`*_ms`), comparable with the `time_ms` of
//! `done` events. A field that is an `Option` is serialised as `null` when absent, never omitted,
//! so QML can test it.
//!
//! The objects deserialise with `#[serde(default)]` and ignore unknown fields, so fields can be
//! added within protocol major 1: a client built against an older crate ignores the new fields,
//! one built against a newer crate fills in defaults for fields an older Skarn does not send. The
//! enums a client reads have an `Unknown` variant for values added later. The structs are not
//! `#[non_exhaustive]`: Skarn builds them (and `ActionReply { screenshot, .. }`, contract A17)
//! with struct literals, and the crate follows Skarn's version, so a new field is a Rust API
//! change the workspace makes in one commit.

use serde::{Deserialize, Serialize};

use crate::action::Action;
use crate::class::Class;
use crate::{BindId, CaptureSessionId, LayerId, OutputName, ProtocolVersion, WindowId, WorkspaceId};

/// A rectangle in global logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// A rectangle in global logical pixels with fractional coordinates (a screenshot's region).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A size in logical pixels; `0` in `min_size`/`max_size` means "no limit".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

/// Who is behind a connection or a client.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Peer {
    pub pid: Option<u32>,
    /// `/proc/<pid>/comm`.
    pub program: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Windows (02 §7.1)

/// A window: an xdg toplevel or a managed X11 window, exactly the set the toplevel lists show.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    /// ext_foreign_toplevel_handle_v1 identifier; unique for the session, never reused.
    pub id: WindowId,
    /// Position in the order windows were listed (1, 2, …; never reused): the toplevel tracker's
    /// `listing_serial` (contract A12). wlr-foreign-toplevel handles are created in this order.
    pub created_seq: u64,
    /// Current title and application id, clipped exactly as the toplevel lists clip them (1024
    /// bytes at a character boundary, contract A13), so they equal the wlr and ext strings.
    pub title: String,
    pub app_id: String,
    /// The title and app id the window had when it was listed (clipped the same way).
    pub initial_title: String,
    pub initial_app_id: String,
    /// Wayland: the client's SO_PEERCRED pid; X11: the XRes client pid, else `_NET_WM_PID`.
    pub pid: Option<u32>,
    pub pid_source: Option<PidSource>,
    /// `/proc/<pid>/comm` of the process.
    pub program: Option<String>,
    pub xwayland: bool,
    pub x11: Option<X11Info>,
    /// The client connected through wp_security_context_v1 (Flatpak).
    pub sandbox: Option<SandboxInfo>,
    /// The workspace the window belongs to; `None` before workspaces exist and while its
    /// workspace has no output.
    pub workspace: Option<WorkspaceId>,
    /// The output of its workspace; `None` when it is on no output.
    pub output: Option<OutputName>,
    /// Client area (no Skarn frame, no client-side shadow). For a minimized window or one on a
    /// hidden workspace: where it returns to.
    pub geometry: Rect,
    /// The outer rectangle of Skarn's frame (titlebar and border); `geometry` without one.
    pub frame: Rect,
    pub min_size: Size,
    pub max_size: Size,
    /// Index in the stacking order among mapped windows, 0 = bottom; `None` when not mapped.
    pub stack: Option<u32>,
    /// It is the active window (`focus.window`).
    pub focused: bool,
    /// Global focus counter when it last became the active window; 0 = never; larger = more
    /// recent.
    pub focus_seq: u64,
    pub last_focused_ms: Option<u64>,
    pub minimized: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    /// Wants attention; cleared when the window becomes active.
    pub urgent: bool,
    /// Mapped in the space: on an active workspace and not minimized.
    pub visible: bool,
    /// Always true (Skarn is a floating compositor), for clients written for tiling ones.
    pub floating: bool,
    /// Who draws the titlebar.
    pub decorations: DecorationMode,
    /// The window this one is a transient (dialog) of, and whether it is modal.
    pub transient_for: Option<WindowId>,
    pub modal: bool,
    /// An idle inhibitor on one of its surfaces is active.
    pub idle_inhibiting: bool,
    /// At least one capture session has this window as its source.
    pub captured: bool,
    /// Screen captures show it black: `set-window-no-screencast` or the window menu marked it,
    /// or a window it is a dialog of.
    pub no_screencast: bool,
    /// It stays above the windows that are not kept so (`set-window-always-on-top`, the window
    /// menu, a rule's `open_on_top`).
    pub always_on_top: bool,
    /// It is on every workspace of its output (`set-window-pinned`, the window menu, a rule's
    /// `open_pinned`): `workspace` is the one that output shows.
    pub pinned: bool,
    /// Tags set with `tag-window` (sorted, unique).
    pub tags: Vec<String>,
    pub icon: WindowIcon,
    /// Its opacity and blur now, and the rules behind them (EFX contract §8.1).
    pub effects: Effects,
}

/// The effects on a window or a layer surface: what the rules and `set-window-opacity` and
/// `set-window-blur` made of its opacity and blur (EFX contract §8.1). The object is the same for
/// both; the answer to "why does this window look like this".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    /// The alpha multiplier the window is drawn with in its current state (focus, fullscreen),
    /// 1 when nothing sets one; a layer surface has one value. Rounded to four decimals.
    pub opacity: f64,
    /// Where the blur behind it comes from now. `off` also when a backdrop cannot show.
    pub blur: BlurSource,
    /// The 1-based indexes, in file order, of the `[[window_rule]]`s (for a layer surface the
    /// `[[layer_rule]]`s) that match it.
    pub rules: Vec<u32>,
}

/// Skarn only ever writes finite opacities, so equality is total and the objects holding one keep
/// their `Eq`.
impl Eq for Effects {}

impl Default for Effects {
    fn default() -> Effects {
        Effects {
            opacity: 1.0,
            blur: BlurSource::Off,
            rules: Vec::new(),
        }
    }
}

/// Where the blur behind a surface comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum BlurSource {
    /// Not blurred.
    #[default]
    Off,
    /// A `blur = "on"` rule.
    Rule,
    /// The client asked for it (`ext-background-effect-v1`, KDE blur) and policy allows it.
    Client,
    /// `set-window-blur on` (or `toggle`) overrides the rules.
    Ipc,
    #[serde(other)]
    Unknown,
}

/// The X11 side of an XWayland window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct X11Info {
    /// The XID.
    pub window_id: u32,
    /// `WM_CLASS` class and instance.
    pub class: String,
    pub instance: String,
    /// `"normal"`, `"dialog"`, `"utility"`, … from `_NET_WM_WINDOW_TYPE`.
    pub window_type: Option<String>,
    pub startup_id: Option<String>,
}

/// The names a sandboxed client connected with (wp_security_context_v1).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxInfo {
    pub engine: Option<String>,
    pub app_id: Option<String>,
    pub instance_id: Option<String>,
}

/// Where a window's pid came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum PidSource {
    /// The Wayland client's socket credentials.
    Credentials,
    /// The X11 resource extension (the X server's view of the client).
    X11Res,
    /// `_NET_WM_PID`, claimed by the client, not verified.
    X11Property,
    #[serde(other)]
    Unknown,
}

/// Who draws a window's titlebar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum DecorationMode {
    #[default]
    Server,
    Client,
    #[serde(other)]
    Unknown,
}

/// A window's icon, resolved by Skarn (02 §14.2).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowIcon {
    pub source: IconSourceKind,
    /// An icon name to look up in the consumer's own theme; never a path.
    pub name: Option<String>,
    /// The desktop entry's `Icon=` when it is an absolute path.
    pub file: Option<String>,
    /// The matched desktop entry (`"org.mozilla.firefox.desktop"`) and its absolute path.
    pub desktop_id: Option<String>,
    pub desktop_file: Option<String>,
    /// `Name=` of the entry, untranslated.
    pub app_name: Option<String>,
    /// For the sources `toplevel-buffer` and `x11` only: a 64 px PNG of the window's own pixels
    /// in the icon cache (contract A15). The event naming it comes after the file exists.
    pub path: Option<String>,
    /// Increases whenever anything above, or the pixels behind `window-icon`, change.
    pub serial: u64,
}

/// Where a window's icon comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum IconSourceKind {
    /// xdg-toplevel-icon's name.
    ToplevelName,
    /// xdg-toplevel-icon's buffers.
    ToplevelBuffer,
    /// A desktop entry's `Icon=`.
    DesktopEntry,
    /// X11 `_NET_WM_ICON`.
    X11,
    #[default]
    None,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------------------------
// Workspaces and outputs (02 §7.2, §7.3)

/// A numbered or special workspace (the model is WM's; this is its IPC face).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    /// `"3"` or `"special:magic"`; stable across restarts (contract A4).
    pub id: WorkspaceId,
    /// 1, 2, … for numbered workspaces; `None` for special ones.
    pub number: Option<u32>,
    /// The user's name for a numbered workspace, or a special workspace's name.
    pub name: Option<String>,
    /// What a bar shows: `name`, else the number.
    pub label: String,
    pub special: bool,
    /// The output it lives on now; `None` while no output exists.
    pub output: Option<OutputName>,
    /// Its configured home output.
    pub home_output: Option<OutputName>,
    /// Shown on its output (a special one: shown over the output's active one).
    pub active: bool,
    /// Active on the focused output.
    pub focused: bool,
    /// One of its windows is urgent.
    pub urgent: bool,
    /// Kept while empty and inactive.
    pub persistent: bool,
    pub windows: u32,
    pub has_fullscreen: bool,
    /// Its most recently active window.
    pub last_window: Option<WindowId>,
}

/// A connected output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Output {
    /// Connector name, the wl_output name.
    pub name: OutputName,
    /// `"<make> <model> (<name>)"`, as wl_output.description.
    pub description: String,
    pub make: String,
    pub model: String,
    pub serial: String,
    /// The raw EDID PNP id.
    pub pnp_id: String,
    pub physical_size_mm: Option<Size>,
    /// Position and logical size in the space.
    pub logical: Rect,
    pub scale: f64,
    /// `"normal"`, `"90"`, …, `"flipped-270"` (the spellings of `[outputs] transform`).
    pub transform: String,
    pub mode: Option<Mode>,
    pub modes: Vec<Mode>,
    /// The focused output (the workspaces' current output).
    pub focused: bool,
    pub power: Power,
    pub vrr: VrrInfo,
    pub hdr: HdrInfo,
    /// Software presentation multiplier; 1.0 leaves native scanout eligible.
    #[serde(default = "default_brightness")]
    pub brightness: f32,
    /// How many times as large the display shows it (the `zoom` action); 1.0: as it is.
    #[serde(default = "default_zoom")]
    pub zoom: f64,
    /// The logical output minus the exclusive zones of layer surfaces.
    pub work_area: Rect,
    pub active_workspace: Option<WorkspaceId>,
    pub special_workspace: Option<WorkspaceId>,
    /// The workspaces on this output, numbered first in order, then special ones by name.
    pub workspaces: Vec<WorkspaceId>,
    /// A `configure-output` override is in effect.
    pub overridden: bool,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            name: Default::default(),
            description: Default::default(),
            make: Default::default(),
            model: Default::default(),
            serial: Default::default(),
            pnp_id: Default::default(),
            physical_size_mm: Default::default(),
            logical: Default::default(),
            scale: Default::default(),
            transform: Default::default(),
            mode: Default::default(),
            modes: Default::default(),
            focused: Default::default(),
            power: Default::default(),
            vrr: Default::default(),
            hdr: Default::default(),
            brightness: 1.0,
            zoom: 1.0,
            work_area: Default::default(),
            active_workspace: Default::default(),
            special_workspace: Default::default(),
            workspaces: Default::default(),
            overridden: Default::default(),
        }
    }
}

fn default_brightness() -> f32 { 1.0 }
fn default_zoom() -> f64 { 1.0 }

/// A display mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Mode {
    pub width: i32,
    pub height: i32,
    pub refresh_mhz: u32,
    pub preferred: bool,
}

/// Variable refresh rate of an output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VrrInfo {
    pub supported: bool,
    /// `"off"`, `"on"` or `"auto"`.
    pub mode: String,
    pub active: bool,
}

/// HDR state of an output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HdrInfo {
    pub capable: bool,
    /// `"off"`, `"on"` or `"auto"` (config or `toggle-hdr` override).
    pub mode: String,
    /// The output is in HDR (PQ) mode now.
    pub active: bool,
    /// cd/m².
    pub sdr_white: f32,
    /// `"gamma22"` or `"srgb"`.
    pub sdr_transfer: String,
    /// Saturation of SDR content in HDR mode: 1.0 is exact. HDR content is never touched.
    pub sdr_saturation: f32,
}

impl Default for HdrInfo {
    fn default() -> Self {
        Self {
            capable: false,
            mode: String::new(),
            active: false,
            sdr_white: 0.0,
            sdr_transfer: String::new(),
            sdr_saturation: 1.0,
        }
    }
}

/// Whether an output is lit (DPMS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Power {
    #[default]
    On,
    Off,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------------------------
// Focus, keyboard, cursor, layers, binds (02 §7.4–7.8)

/// Where the focus is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Focus {
    /// The active window: the one with the keyboard focus, or the last one that had it while a
    /// layer surface or one of Skarn's dialogs holds the keyboard.
    pub window: Option<WindowId>,
    /// The focused output.
    pub output: Option<OutputName>,
    /// The focused output's active workspace.
    pub workspace: Option<WorkspaceId>,
    /// Who holds the keyboard now.
    pub keyboard: KeyboardHolder,
    /// The layer surface holding the keyboard.
    pub layer: Option<LayerId>,
}

/// Who holds the keyboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum KeyboardHolder {
    Window,
    Layer,
    /// One of Skarn's own dialogs.
    Dialog,
    /// The lock screen.
    Lock,
    #[default]
    None,
    #[serde(other)]
    Unknown,
}

/// The keyboard's layouts and settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyboard {
    /// The layouts of the keymap in group order.
    pub layouts: Vec<KeyboardLayout>,
    /// Index of the active layout (xkb group).
    pub current: u32,
    pub rules: String,
    pub model: String,
    pub options: Vec<String>,
    pub caps_lock: bool,
    pub num_lock: bool,
    /// Milliseconds.
    pub repeat_delay: i32,
    /// Hertz.
    pub repeat_rate: i32,
}

/// One layout of the keymap.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardLayout {
    /// The xkb full name (`"Swedish"`).
    pub name: String,
    /// The short name (`"se"`).
    pub short: String,
    /// `"nodeadkeys"` or `""`.
    pub variant: String,
}

/// The pointer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Cursor {
    /// Global logical position.
    pub x: f64,
    pub y: f64,
    pub output: Option<OutputName>,
    /// Position relative to that output's top-left corner.
    pub output_x: f64,
    pub output_y: f64,
    pub over: CursorTarget,
    pub window: Option<WindowId>,
    pub layer: Option<LayerId>,
    /// The client asked for no cursor.
    pub hidden: bool,
}

/// What is under the pointer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum CursorTarget {
    Window,
    /// Skarn's titlebar or border of a window.
    Decoration,
    Layer,
    /// One of Skarn's own dialogs.
    Dialog,
    #[default]
    None,
    #[serde(other)]
    Unknown,
}

/// A layer surface (panels, launchers, wallpapers).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layer {
    pub id: LayerId,
    pub namespace: String,
    pub output: Option<OutputName>,
    /// `"background"`, `"bottom"`, `"top"` or `"overlay"`.
    pub layer: String,
    pub geometry: Rect,
    pub anchor: Anchor,
    pub exclusive_zone: i32,
    /// `"none"`, `"exclusive"` or `"on-demand"`.
    pub keyboard_interactivity: String,
    pub focused: bool,
    pub pid: Option<u32>,
    pub program: Option<String>,
    /// Its opacity and blur now, and the `[[layer_rule]]`s behind them (EFX contract §8.1).
    pub effects: Effects,
}

/// The edges a layer surface is anchored to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Anchor {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

/// A key binding: a `[binds]` entry, a runtime bind of a connection, or a portal global shortcut.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bind {
    pub id: BindId,
    /// The canonical chord (`"Super+Shift+E"`).
    pub chord: String,
    /// For people, or the description the client gave.
    pub description: String,
    pub source: BindSource,
    /// The action of a config bind.
    pub action: Option<Action>,
    /// Config origin: default, panel-default, config, or switcher; empty on older servers.
    pub origin: String,
    /// Exact config value, including flags.
    pub value: Option<crate::bind::BindValue>,
    /// The built-in value replaced by this chord, when one exists.
    pub default_value: Option<crate::bind::BindValue>,
    /// The connection owning a client bind.
    pub owner: Option<Peer>,
    /// The application of a portal global shortcut.
    pub app_id: Option<String>,
    /// For client binds: when it fires.
    pub on: Option<BindOn>,
}

/// Where a bind comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum BindSource {
    #[default]
    Config,
    Client,
    Portal,
    #[serde(other)]
    Unknown,
}

/// When a runtime bind notifies its owner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BindOn {
    #[default]
    Press,
    Release,
    Both,
}

// ---------------------------------------------------------------------------------------------
// Config, capture, session, input devices, version (02 §7.9, §7.10)

/// The state of Skarn's config file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigInfo {
    pub path: String,
    /// The last load or reload succeeded.
    pub ok: bool,
    /// Its error (with line and column) when it failed; the previous config stays in effect.
    pub error: Option<String>,
    /// Reload attempts since start (so every attempt is a change).
    pub reloads: u64,
    pub time_ms: u64,
}

/// A capture session: a screencast or a window capture.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureSession {
    pub id: CaptureSessionId,
    /// `"image"` (ext-image-copy-capture session) or `"cursor"` (cursor session).
    pub kind: String,
    pub target: CaptureTarget,
    pub client: Peer,
    /// Created by xdg-desktop-portal-skarn (a screencast the user picked).
    pub portal: bool,
    pub since_ms: u64,
}

/// What is captured: `{"output": "DP-1"}`, `{"window": "<id>"}`, `"all-outputs"`, or (for
/// screenshots) `{"region": {…}}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum CaptureTarget {
    Output(OutputName),
    Window(WindowId),
    /// Every output composed (what capture code once called the "workspace", contract A26).
    #[default]
    AllOutputs,
    Region(Rect),
}

/// The session's state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    /// ext-session-lock is locked.
    pub locked: bool,
    /// Idle is inhibited: a visible idle inhibitor or an `inhibit-idle` holder.
    pub idle_inhibited: bool,
    /// What holds the idle auto-lock (`[idle] lock_after`) off now, besides `idle_inhibited`:
    /// `"fullscreen"` (a window covers its output) and `"mpris"` (a media player is playing).
    /// Empty when nothing does, and without the panel, whose lock it is. The lock action is
    /// never held.
    pub lock_held_by: Vec<String>,
    /// What keeps the outputs from being switched off by the idle timer (`[idle]
    /// screen_off_after`) now, besides `idle_inhibited`: the same names, by the
    /// `screen_off_inhibit_*` keys. Empty when nothing does, while the session is locked, and
    /// without the panel. `set-output-power` is never held.
    pub screen_off_held_by: Vec<String>,
    /// The time (on the `time_ms` clock) of the last physical or virtual-device input, `None`
    /// before the first (contract A20, A36). IPC input and the typist never move it. A change of
    /// this field alone is published at most once a second. There is no boolean `idle`: idleness
    /// depends on a timeout the client chooses.
    pub last_activity_ms: Option<u64>,
}

/// A libinput device (synthetic devices are not listed).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct InputDevice {
    pub name: String,
    /// `"event7"`.
    pub sysname: String,
    pub vendor: u32,
    pub product: u32,
    /// Any of `"keyboard"`, `"pointer"`, `"touch"`, `"tablet"`, `"tablet-pad"`, `"gesture"`,
    /// `"switch"`.
    pub capabilities: Vec<String>,
}

/// What a clipboard history entry holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClipboardKind {
    /// Plain text.
    #[default]
    Text,
    /// A picture (stored as PNG).
    Image,
    /// Files and folders (a `text/uri-list`).
    Files,
    /// Text that is a single web address.
    Link,
    /// Text that is exactly a colour (`#rrggbb`, `rgb()`, …).
    Colour,
    /// A kind added later.
    #[serde(other)]
    Unknown,
}

impl ClipboardKind {
    /// The wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            ClipboardKind::Text => "text",
            ClipboardKind::Image => "image",
            ClipboardKind::Files => "files",
            ClipboardKind::Link => "link",
            ClipboardKind::Colour => "colour",
            ClipboardKind::Unknown => "unknown",
        }
    }
}

/// An entry of the clipboard history (the `clipboard` class). Never carries pixels. In events
/// `preview` is `null` and `files` empty: they say what was copied, which the events do not.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipboardEntry {
    /// Increasing: the newest entry has the largest id. Copying an entry again (or putting it
    /// back) gives it a new id.
    pub id: u64,
    pub kind: ClipboardKind,
    /// What its main form is offered as: `"text/plain;charset=utf-8"`, `"image/png"`,
    /// `"text/uri-list"`.
    pub mime: String,
    /// The size of the content (text and images; 0 for files).
    pub bytes: u64,
    /// Images only, in pixels.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Files only: how many files and folders the copy names.
    pub count: Option<u32>,
    /// The application that copied it, when known.
    pub app_id: Option<String>,
    /// When it was copied, in milliseconds of the Unix epoch (wall-clock time, unlike the
    /// monotonic `*_ms` of the other objects).
    pub copied_unix_ms: i64,
    /// A text preview of at most 256 characters (the colour or address, for those kinds);
    /// `null` for images and files, and in events.
    pub preview: Option<String>,
    /// Files only: the paths of the first files (at most five); `count` says how many there are.
    pub files: Vec<String>,
}

/// What `version` answers (and `hello`, with the permissions).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Version {
    /// Skarn's version.
    pub compositor: String,
    /// The git commit it was built from, when known.
    pub commit: Option<String>,
    pub ipc: ProtocolVersion,
    /// Optional capabilities present in this build and session (02 §5): `workspaces`,
    /// `screenshot`, `pick-color`, `pick-window`, `dpms`, `virtual-keyboard`, `virtual-pointer`,
    /// `typing`, `icons`, `x11-icons`, `runtime-binds`, `configure-output`, `clipboard-history`.
    pub features: Vec<String>,
}

/// What a connection may do.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
    pub peer: Peer,
    pub sandboxed: bool,
    pub allowed: Vec<Class>,
}

/// A colour picked with `pick-color`: sRGB, 0–1.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Color {
    pub r: f64,
    pub g: f64,
    pub b: f64,
    /// `"#rrggbb"`.
    pub hex: String,
}

// ---------------------------------------------------------------------------------------------
// Screenshots (02 §15.2 merged with 03 §3.8, contract A17)

/// A finished screenshot: the `screenshot` method's and action's reply, and the
/// `screenshot-taken` event (with `text` always `null` there).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenshotInfo {
    /// The screenshot's id, from 1, never reused while Skarn runs.
    pub id: u64,
    /// What the user chose; `done` for non-interactive requests.
    pub action: FinishAction,
    /// The PNG's size in pixels.
    pub width: u32,
    pub height: u32,
    /// Pixels per logical pixel.
    pub scale: f64,
    /// What was captured, resolved (a `focused-window` target names the window).
    pub target: CaptureTarget,
    /// The captured area in the global logical layout (a window: its geometry then).
    pub region: RectF,
    pub path: Option<String>,
    /// The HDR picture saved next to the file (`[screenshot] hdr`): 16 bits, PQ, BT.2020.
    pub hdr_path: Option<String>,
    /// The size of the PNG written to the file or the fd.
    pub bytes: u64,
    pub clipboard: Option<ClipboardContent>,
    /// The OCR text, when the user chose OCR (never in the event).
    pub text: Option<String>,
    /// Some pixel came from an HDR source.
    pub hdr_content: bool,
    pub requester: Requester,
    pub time_ms: u64,
}

/// How the user finished an interactive screenshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum FinishAction {
    /// Enter or ✓ (and every non-interactive screenshot).
    #[default]
    Done,
    Copy,
    Save,
    Ocr,
    #[serde(other)]
    Unknown,
}

/// What a screenshot put on the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ClipboardContent {
    Image,
    Text,
    #[serde(other)]
    Unknown,
}

/// Who asked for a screenshot: `"bind"` or `{"ipc": Peer}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Requester {
    /// The user's own key press.
    #[default]
    Bind,
    Ipc(Peer),
}
