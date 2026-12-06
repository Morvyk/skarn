//! Configuration file (`$XDG_CONFIG_HOME/skarn/config.toml`), key bindings, process
//! spawning and live reload.
//!
//! The file is parsed into [`Config`] with serde; every table is optional and every key has a
//! default, so an empty (or missing) file is a valid configuration. `[binds]` chords are parsed
//! by [`parse_keybind`] into [`Keybind`]s that [`crate::input`] matches against key presses.
//! Their chords are [`Chord`]s ([`parse_chord`]), as are applications' global shortcuts.
//! [`watch`] reloads the file when it changes; [`Skarn::reload_config`] is the shared reload
//! path for the watcher and the `reload-config` action.
//!
//! Processes started by `spawn` actions and `[general] startup` are detached (own process
//! group, no stdio) but their [`Child`] handles are kept in [`Skarn::children`] and reaped with
//! `try_wait` ([`Skarn::reap_children`]) once per main-loop turn and before every spawn, so
//! exited clients never linger as zombies and a missing program is a logged error rather than
//! a crash (ignoring `SIGCHLD` would make `std`'s exec-failure path panic). Every child gets
//! the same desktop variables ([`desktop_env`]) as the portal and the services D-Bus starts.
//!
//! See `config.example.toml` and `docs/HDR.md`.

pub mod devices;
pub mod keyboard;
pub mod lint;
pub mod watch;

#[cfg(test)]
mod settings_tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Mutex, OnceLock},
};

use serde::{Deserialize, Serialize};
use smithay::{
    input::keyboard::{keysyms, xkb, Keysym, ModifiersState},
    reexports::input::{AccelProfile, Device as InputDevice},
};
use tracing::{debug, error, info, warn};

use crate::{
    capture::policy::CapturePolicy,
    color::{ColorMode, SdrTransfer},
    portal::supervisor::Supervisor,
    state::Skarn,
};

/// Top-level configuration. Every table serialises in its own spellings, so the effective config
/// reads back as the file would write it (`config-get`, contract A27).
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    /// Keyed by output name (`DP-1`, `HDMI-A-1`, ...) or `"*"` for defaults.
    pub outputs: BTreeMap<String, OutputConfig>,
    /// Key bindings: `"Super+Return" = { spawn = "kitty" }`, `"Super+Shift+E" = "exit"`. A value
    /// holding an IPC-only action is refused here, with its line and column ([`BindValue`]).
    pub binds: BTreeMap<String, BindValue>,
    /// Titlebar and border appearance.
    pub decorations: crate::decor::DecorationsConfig,
    /// Pointer behaviour.
    pub input: InputConfig,
    /// Screen capture and sharing.
    pub capture: CaptureConfig,
    /// Workspace behaviour and rules.
    pub workspaces: crate::workspace::WorkspacesConfig,
    /// The IPC socket.
    pub ipc: crate::ipc::IpcConfig,
    /// The Alt+Tab window switcher.
    pub switcher: crate::switcher::SwitcherConfig,
    /// Edge snapping while a window is dragged (see [`crate::snap`]).
    pub snap: crate::snap::SnapConfig,
    /// The native screenshot tool.
    #[serde(deserialize_with = "crate::screenshot::config::checked")]
    pub screenshot: crate::screenshot::ScreenshotConfig,
    /// What wakes outputs that are off.
    pub idle: crate::power::IdleConfig,
    /// The session lock's colour and recovery command.
    pub lock: crate::lock::LockConfig,
    /// Skarn's own panel, which `[general] panel` switches on (see [`crate::panel::config`]).
    pub panel: crate::panel::config::PanelConfig,
    /// The global blur look (see [`crate::effects`]).
    pub blur: crate::effects::config::BlurConfig,
    /// Rules for windows: opacity and blur by app id, title, class, state... in file order.
    pub window_rule: Vec<crate::effects::config::WindowRule>,
    /// Rules for layer-shell surfaces, matched by namespace and layer.
    pub layer_rule: Vec<crate::effects::config::LayerRule>,
    /// Rules for the native panel's surfaces, matched by kind.
    pub panel_rule: Vec<crate::effects::config::PanelRule>,
    /// Animations of windows and workspaces (see [`crate::anim`]).
    pub animations: crate::anim::AnimConfig,
    /// The shadows of the panel's surfaces and of windows (see [`crate::shadows`]).
    pub shadows: crate::shadows::ShadowsConfig,
    /// The night light (see [`crate::night_light`]).
    #[serde(deserialize_with = "crate::night_light::checked")]
    pub night_light: crate::night_light::NightLightConfig,
    /// The laptop lid (see [`crate::lid`]).
    #[serde(deserialize_with = "crate::lid::checked")]
    pub lid: crate::lid::LidConfig,
}

impl Config {
    /// The defaults with `[general] panel = false`: what the panel's start, which is applied as a
    /// change of config, starts from ([`Skarn::start_panel`]).
    pub fn without_panel() -> Config {
        let mut config = Config::default();
        config.general.panel = false;
        config
    }
}

/// `[capture]`: who may capture the screen directly, and whether sharing is shown.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CaptureConfig {
    /// Which clients may use the capture protocols without the portal and its picker
    /// (see [`crate::capture::policy`]).
    pub clients: CapturePolicy,
    /// Show an indicator on every output while an application captures the screen
    /// ([`crate::ui::indicator`]).
    pub indicator: bool,
    /// Whether window previews (hyprland-toplevel-export streams, [`crate::capture::export`])
    /// count as sharing: they light the indicator, are listed and are ended by `stop-sharing`.
    pub indicator_previews: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        CaptureConfig {
            clients: CapturePolicy::Unsandboxed,
            indicator: true,
            indicator_previews: false,
        }
    }
}

/// `[input]`: how libinput treats pointing devices ([`devices`]), who may add virtual ones, and
/// whether the keyboard focus follows the pointer.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct InputConfig {
    /// Pointer acceleration profile, of mice and whatever else is no touchpad.
    pub accel_profile: PointerAccel,
    /// Pointer speed from -1 (slowest) to 1 (fastest); 0 is the device's own rate, which
    /// with the flat profile means one device unit gives one pixel of motion.
    pub accel_speed: f64,
    /// The content follows the wheel, as it follows the fingers on a phone.
    pub natural_scroll: bool,
    /// The left and right buttons swapped.
    pub left_handed: bool,
    /// Left and right pressed together are the middle button; unset: the device's default
    /// (on for a mouse without one).
    pub middle_emulation: Option<bool>,
    /// How a device scrolls besides its wheel; unset: the device's default.
    pub scroll_method: Option<devices::ScrollMethod>,
    /// What a device scrolls is multiplied by this.
    #[serde(deserialize_with = "devices::checked_factor")]
    pub scroll_factor: f64,
    /// `[input.touchpad]`: what touchpads get instead of the keys above.
    pub touchpad: devices::TouchpadConfig,
    /// `[input.touchscreen]`: touchscreens ([`crate::touch`]).
    pub touchscreen: devices::TouchscreenConfig,
    /// `[input.tablet]`: drawing tablets ([`crate::tablet`]).
    pub tablet: devices::TabletConfig,
    /// `[input.devices."<name>"]`: one device's own settings, by its libinput name.
    pub devices: BTreeMap<String, devices::DeviceConfig>,
    /// zwp_virtual_keyboard_v1 and zwlr_virtual_pointer_v1 for unsandboxed clients (wtype,
    /// wlrctl, wayvnc, lan-mouse, fcitx5). Applied on reload: the globals appear or go.
    pub virtual_devices: bool,
    /// zwp_text_input_v3 for applications and zwp_input_method_v2 for an unsandboxed input
    /// method (fcitx5, ibus) ([`crate::ime`]). Applied on reload: the globals appear or go.
    pub input_method: bool,
    /// Honour `zwp_keyboard_shortcuts_inhibitor_v1` (a virtual machine, a remote desktop): while
    /// the focused surface holds one, Skarn's binds other than `when-inhibited` ones go to it
    /// ([`crate::shortcuts_inhibit`]). Applied on reload.
    pub shortcuts_inhibit: bool,
    /// The keyboard focus follows the pointer onto windows, without raising them
    /// ([`crate::pointer_binds`]). Off by default: a click focuses (and raises).
    pub focus_follows_mouse: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        InputConfig {
            accel_profile: PointerAccel::default(),
            accel_speed: 0.0,
            natural_scroll: false,
            left_handed: false,
            middle_emulation: None,
            scroll_method: None,
            scroll_factor: 1.0,
            touchpad: devices::TouchpadConfig::default(),
            touchscreen: devices::TouchscreenConfig::default(),
            tablet: devices::TabletConfig::default(),
            devices: BTreeMap::new(),
            virtual_devices: true,
            input_method: true,
            shortcuts_inhibit: true,
            focus_follows_mouse: false,
        }
    }
}

/// Pointer acceleration profile (`[input] accel_profile`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum PointerAccel {
    /// libinput's default: the pointer travels further the faster the device is moved, so
    /// the same hand movement crosses more of the screen when made quickly.
    #[serde(rename = "adaptive", alias = "default")]
    Adaptive,
    /// No acceleration: pointer motion follows the device exactly, which with
    /// `accel_speed = 0` is 1:1. What games and drawing applications expect. Skarn's default.
    #[default]
    #[serde(rename = "flat", alias = "none", alias = "linear", alias = "raw")]
    Flat,
}

impl PointerAccel {
    /// The libinput profile.
    pub fn profile(&self) -> AccelProfile {
        match self {
            PointerAccel::Adaptive => AccelProfile::Adaptive,
            PointerAccel::Flat => AccelProfile::Flat,
        }
    }

    /// The config spelling, for the log.
    pub fn as_str(&self) -> &'static str {
        match self {
            PointerAccel::Adaptive => "adaptive",
            PointerAccel::Flat => "flat",
        }
    }
}

impl InputConfig {
    /// The speed clamped to the range libinput accepts; anything outside it (or a NaN from a
    /// malformed file) is rejected by `config_accel_set_speed`.
    pub fn speed(&self) -> f64 {
        devices::speed(self.accel_speed)
    }
}

/// Applies `[input]` to one libinput device: its settings under `config`
/// ([`devices::device_settings`]) handed to libinput ([`devices::apply_device_settings`]).
/// Returns them, for the one libinput takes no part in (`scroll_factor`).
pub fn apply_device_config(device: &mut InputDevice, config: &InputConfig) -> devices::DeviceSettings {
    let settings = devices::device_settings(config, &device.name(), devices::is_touchpad(device));
    devices::apply_device_settings(device, &settings);
    settings
}

/// What happens to a fullscreen window when another window of its output takes the focus
/// (`[general] fullscreen_unfocus`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum FullscreenUnfocus {
    /// It goes behind the window that took the focus (still fullscreen-sized and running) and
    /// covers the output again when it is focused again.
    #[default]
    Lower,
    /// It is minimized, and fullscreen again when restored.
    Minimize,
    /// It keeps covering the output whatever has the focus.
    Keep,
}

impl FullscreenUnfocus {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            FullscreenUnfocus::Lower => "lower",
            FullscreenUnfocus::Minimize => "minimize",
            FullscreenUnfocus::Keep => "keep",
        }
    }
}

/// `[general]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct GeneralConfig {
    /// Xcursor theme name (`XCURSOR_THEME` when unset).
    pub cursor_theme: Option<String>,
    /// Cursor size in logical pixels (`XCURSOR_SIZE` or 24 when unset).
    pub cursor_size: Option<u32>,
    /// Key repeat delay in milliseconds.
    pub repeat_delay: i32,
    /// Key repeat rate in Hz.
    pub repeat_rate: i32,
    /// xkb layout(s), comma separated (`"se"`, `"us,se"`). Unset: taken from the system, see
    /// [`keyboard::detect`].
    pub keyboard_layout: Option<String>,
    /// xkb variant(s), one per layout (`"nodeadkeys"`).
    pub keyboard_variant: Option<String>,
    /// xkb model (`"pc105"`).
    pub keyboard_model: Option<String>,
    /// xkb options, comma separated (`"caps:escape,grp:alt_shift_toggle"`).
    pub keyboard_options: Option<String>,
    /// xkb rules file (`"evdev"`); almost never set.
    pub keyboard_rules: Option<String>,
    /// Commands run once at startup (e.g. a terminal or a bar), once the portal is ready.
    pub startup: Vec<String>,
    /// Run the XDG autostart entries with them (see [`crate::autostart`]).
    pub autostart: bool,
    /// Run XWayland so X11 applications work (`DISPLAY` is exported to clients).
    pub xwayland: bool,
    /// Run xdg-desktop-portal-skarn (see [`crate::portal`]).
    pub portal: bool,
    /// Draw Skarn's own panel and run its helpers (skarn-panel-helper, skarn-auth), with
    /// `[panel]`'s settings. false: nothing of the panel exists, as in S1 (see [`crate::panel`]).
    pub panel: bool,
    /// Export the session environment to D-Bus activation and the systemd user manager, which
    /// every graphical session of the user shares (see [`crate::portal`]). Skarn puts back what
    /// it found there when it exits ([`crate::portal::shared_env`]).
    pub export_environment: bool,
    /// Add `--qt-version=6` to `CHROME_EXTRA_FLAGS` for Skarn's children ([`chromium_flags`]):
    /// outside KDE Plasma 6, Chromium otherwise loads its Qt 5 shim first and hands it
    /// `-platform wayland`, which aborts the browser where qt5-wayland is not installed.
    pub chromium_prefer_qt6: bool,
    /// Set `GNOME_DESKTOP_SESSION_ID` for Skarn's children ([`keyring_mark`]): on a desktop
    /// Chromium's code does not know by name, an Electron application otherwise keeps its secrets
    /// in no keyring at all, and one that asks for real encryption keeps no login.
    pub chromium_keyring: bool,
    /// Variables for every program Skarn starts, and for the session environment with
    /// `export_environment` ([`child_env`], [`export_env`]): `{ QT_QPA_PLATFORMTHEME = "qt6ct" }`.
    /// A name must be non-empty and hold no `=` or NUL, and may not be one Skarn sets itself
    /// ([`RESERVED_ENV`]); a value may hold no NUL.
    #[serde(deserialize_with = "env_vars")]
    pub env: BTreeMap<EnvName, String>,
    /// Start `[binds]` from Skarn's default set ([`default_binds`]), which the table is merged
    /// over chord by chord; false leaves only the table (and the `exit` safety net).
    pub default_binds: bool,
    /// What a fullscreen window does when another window of its output takes the focus.
    pub fullscreen_unfocus: FullscreenUnfocus,
    /// The buttons GTK applications draw in their own titlebars, which Skarn sets as GTK's
    /// setting when it starts and when this changes ([`crate::gtk`]). Empty: GTK's setting is
    /// left alone.
    pub gtk_button_layout: GtkButtonLayout,
    /// The standing Skarn's main thread takes with the scheduler when the session starts:
    /// real-time, a high priority, or what it was started with ([`crate::priority`]).
    pub priority: crate::priority::Priority,
    /// Blend what is translucent in linear light instead of in the framebuffer's encoding: a
    /// frame is composed in the output's linear working state and encoded once
    /// ([`crate::backend`], `brightness::compose`). Never a frame that shows real HDR content,
    /// which is composed as without the key, nor one a fullscreen window covers.
    pub linear_blending: bool,
}

/// `[general] gtk_button_layout`: a titlebar's buttons in the syntax of GTK's
/// `gtk-decoration-layout`: the names before the `:` are at the titlebar's start, those after it
/// at its end, comma separated, each one of [`GtkButtonLayout::NAMES`]. `""` asks for nothing.
/// Checked when the config is read, so what reaches `gsettings` is only ever these names.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct GtkButtonLayout(String);

impl GtkButtonLayout {
    /// What matches Skarn's own titlebars: the window's icon at the start; minimize, maximize
    /// and close at the end.
    pub const SKARN: &'static str = "icon:minimize,maximize,close";

    /// The names GTK knows.
    pub const NAMES: [&'static str; 6] = ["icon", "menu", "appmenu", "minimize", "maximize", "close"];

    /// Validates `text`: empty, or two comma-separated lists of [`GtkButtonLayout::NAMES`]
    /// (either may be empty) with one `:` between them.
    pub fn new(text: &str) -> Result<GtkButtonLayout, String> {
        if text.is_empty() {
            return Ok(GtkButtonLayout(String::new()));
        }
        let Some((start, end)) = text.split_once(':') else {
            return Err(format!(
                "gtk_button_layout {text:?} needs a ':' between the buttons at the titlebar's start and those at its end (like {:?})",
                GtkButtonLayout::SKARN
            ));
        };
        if end.contains(':') {
            return Err(format!("gtk_button_layout {text:?} has more than one ':'"));
        }
        for name in [start, end]
            .into_iter()
            .filter(|side| !side.is_empty())
            .flat_map(|side| side.split(','))
        {
            if !GtkButtonLayout::NAMES.contains(&name) {
                return Err(format!(
                    "unknown titlebar button {name:?} in gtk_button_layout ({})",
                    GtkButtonLayout::NAMES.join(", ")
                ));
            }
        }
        Ok(GtkButtonLayout(text.to_owned()))
    }

    /// The layout as GTK reads it; empty when Skarn is to leave GTK's setting alone.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for GtkButtonLayout {
    fn default() -> Self {
        GtkButtonLayout(GtkButtonLayout::SKARN.to_owned())
    }
}

impl TryFrom<String> for GtkButtonLayout {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        GtkButtonLayout::new(&text)
    }
}

impl From<GtkButtonLayout> for String {
    fn from(layout: GtkButtonLayout) -> String {
        layout.0
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        GeneralConfig {
            cursor_theme: None,
            cursor_size: None,
            repeat_delay: crate::state::KEY_REPEAT_DELAY_MS,
            repeat_rate: crate::state::KEY_REPEAT_RATE,
            keyboard_layout: None,
            keyboard_variant: None,
            keyboard_model: None,
            keyboard_options: None,
            keyboard_rules: None,
            startup: Vec::new(),
            autostart: true,
            xwayland: true,
            portal: true,
            panel: true,
            export_environment: true,
            chromium_prefer_qt6: true,
            chromium_keyring: true,
            env: BTreeMap::new(),
            default_binds: true,
            fullscreen_unfocus: FullscreenUnfocus::Lower,
            gtk_button_layout: GtkButtonLayout::default(),
            priority: crate::priority::Priority::default(),
            linear_blending: false,
        }
    }
}

/// The variables Skarn sets for its children itself, which `[general] env` may not set:
/// `WAYLAND_DISPLAY` and `DISPLAY` name Skarn's servers, the desktop variables route portals and
/// settings to Skarn ([`desktop_env`]), `SKARN_SOCKET` and `SKARN_EXE` reach Skarn's IPC
/// ([`ipc_env`]), and the cursor has its own keys ([`cursor_env`]).
pub const RESERVED_ENV: [&str; 9] = [
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XDG_SESSION_TYPE",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "SKARN_SOCKET",
    "SKARN_EXE",
    "XCURSOR_THEME",
    "XCURSOR_SIZE",
];

/// The name of a variable of `[general] env`, validated.
///
/// Every variable Skarn hands its children is named by a `&'static str` (the environment is
/// built from constant names, and the portal's export keeps them). A configured name is
/// interned once for the life of the process ([`EnvName::new`]): there are a handful of them,
/// and a name set again on reload is the same string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EnvName(&'static str);

/// Every name [`EnvName::new`] interned, which [`export_env`] looks through for the ones a
/// reload dropped.
static ENV_NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

impl EnvName {
    /// Validates `name`: non-empty, no `=` or NUL, not one of [`RESERVED_ENV`].
    pub fn new(name: &str) -> Result<EnvName, String> {
        if name.is_empty() {
            return Err("an environment variable needs a name".into());
        }
        if name.contains(['=', '\0']) {
            return Err(format!("the environment variable name {name:?} holds '=' or NUL"));
        }
        if RESERVED_ENV.contains(&name) {
            return Err(format!("{name} is set by Skarn itself and cannot be set in [general] env"));
        }
        let mut names = ENV_NAMES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(interned) = names.get(name) {
            return Ok(EnvName(interned));
        }
        let interned: &'static str = Box::leak(name.to_owned().into_boxed_str());
        names.insert(interned);
        Ok(EnvName(interned))
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }
}

impl Serialize for EnvName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for EnvName {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        EnvName::new(&name).map_err(serde::de::Error::custom)
    }
}

/// `[general] env`: the names validate themselves ([`EnvName`]); a value may hold no NUL, which
/// no environment can carry.
fn env_vars<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<EnvName, String>, D::Error> {
    let vars = BTreeMap::<EnvName, String>::deserialize(deserializer)?;
    if let Some((name, _)) = vars.iter().find(|(_, value)| value.contains('\0')) {
        return Err(serde::de::Error::custom(format!(
            "the value of {} holds a NUL character",
            name.as_str()
        )));
    }
    Ok(vars)
}

/// Unlike `Option<T>`, this wrapper remembers that a JSON null was explicitly present.
/// Config JSON round trips must preserve the same per-setting inheritance as TOML.
struct Written<T>(Option<T>);
impl<T> Default for Written<T> { fn default() -> Self { Self(None) } }
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Written<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(|value| Self(Some(value)))
    }
}

/// Keep the accepted fields, resolved defaults and inheritance in one declaration.
/// The presence set distinguishes an explicitly written default from an absent key.
macro_rules! output_config {
    ($( $(#[$meta:meta])* $field:ident: $ty:ty = $default:expr; )+) => {
        #[derive(Clone, Debug, PartialEq)]
        pub struct OutputConfig {
            $( $(#[$meta])* pub $field: $ty, )+
            pub(crate) specified: std::collections::BTreeSet<&'static str>,
        }
        impl Serialize for OutputConfig {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(self.specified.len()))?;
                $( if self.specified.contains(stringify!($field)) { map.serialize_entry(stringify!($field), &self.$field)?; } )+
                map.end()
            }
        }
        impl Default for OutputConfig {
            fn default() -> Self {
                Self { $( $field: $default, )+ specified: [$(stringify!($field)),+].into_iter().collect() }
            }
        }
        impl<'de> Deserialize<'de> for OutputConfig {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(Default, Deserialize)]
                #[serde(default, deny_unknown_fields)]
                struct Entry { $( $field: Written<$ty>, )+ }
                let entry = Entry::deserialize(deserializer)?;
                let mut value = Self::default();
                value.specified.clear();
                $( if let Some(field) = entry.$field.0 { value.$field = field; value.specified.insert(stringify!($field)); } )+
                if !value.brightness.is_finite() || !(0.05..=1.0).contains(&value.brightness) {
                    return Err(serde::de::Error::custom("brightness must be a finite number in 0.05 ..= 1.0"));
                }
                if !value.sdr_saturation.is_finite() || !(0.0..=2.0).contains(&value.sdr_saturation) {
                    return Err(serde::de::Error::custom("sdr_saturation must be a finite number in 0.0 ..= 2.0"));
                }
                Ok(value)
            }
        }
        impl OutputConfig {
            /// Per-setting connector overrides over `[outputs."*"]` and built-ins.
            pub fn inherit(&self, defaults: &Self) -> Self {
                let mut value = defaults.clone();
                $( if self.specified.contains(stringify!($field)) { value.$field.clone_from(&self.$field); } )+
                value.specified = Self::default().specified;
                value
            }
        }
    };
}

output_config! {
    /// `false` disables the output.
    enabled: bool = true;
    /// `"3840x2160@144"`, `"3840x2160"` or `"max"`; preferred when unset.
    mode: Option<String> = None;
    /// Logical position; laid out left to right when unset.
    position: Option<[i32; 2]> = None;
    /// Integer or fractional scale.
    scale: Option<f64> = None;
    /// normal, 90, 180, 270, flipped, flipped-90, flipped-180, flipped-270.
    transform: Option<String> = None;
    /// off, on or auto.
    hdr: ColorMode = ColorMode::Sdr;
    /// Luminance of SDR white in HDR mode, cd/m².
    sdr_white: f32 = crate::color::OutputColorState::DEFAULT_SDR_WHITE;
    /// Final presentation multiplier, 0.05 ..= 1.0.
    brightness: f32 = 1.0;
    /// gamma22 or srgb: decoding of SDR content in HDR mode.
    sdr_transfer: SdrTransfer = SdrTransfer::Gamma22;
    /// Saturation of SDR content in HDR mode, 0.0 ..= 2.0 (1.0: exact). HDR content never.
    sdr_saturation: f32 = 1.0;
    /// HDR metadata overrides, cd/m²; display values when absent.
    max_luminance: Option<f32> = None;
    min_luminance: Option<f32> = None;
    max_fall: Option<f32> = None;
    /// Seconds in HDR after the last HDR surface disappears (auto mode).
    auto_hdr_timeout: f32 = 3.0;
    /// off, on or auto (fullscreen).
    vrr: crate::backend::vrr::VrrMode = crate::backend::vrr::VrrMode::Off;
    /// Let a fullscreen window that asks for it tear (see [`crate::tearing`]). Off unless asked for.
    tearing: bool = false;
    /// The output whose picture this one shows instead of being a screen of its own (see
    /// [`crate::mirror`]).
    mirror: Option<String> = None;
    /// The monitor's ICC profile, a file: its own primaries and curve, which SDR content is
    /// converted to (see [`crate::color::icc`]). Not applied in HDR mode.
    icc_profile: Option<String> = None;
}

/// What a key binding does: the IPC's action type, one vocabulary for `[binds]`, the IPC's
/// `action` method and `skarn msg` (contract A1). Its three written forms and their rules are
/// `skarn_ipc::action`'s; an unknown key next to the action (`{ spawn = "kitty", bogus = 1 }`) is
/// still a parse error rather than being silently ignored.
pub use skarn_ipc::action::{Action, Command};
/// A `[binds]` value: an action with its bind flags (`repeat`, `when-locked`, `when-inhibited`),
/// or `"none"` (contract A2).
pub use skarn_ipc::bind::{BindFlags, BindValue};

/// A parsed key binding.
#[derive(Clone, Debug, PartialEq)]
pub struct Keybind {
    pub logo: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Lower-case (layout-independent) keysym.
    pub keysym: Keysym,
    pub action: Action,
    /// `when-locked`: fires while the session is locked (the key filter applies it, WM.13).
    pub locked: bool,
    /// `when-inhibited`: fires while keyboard shortcuts are inhibited (WM.16).
    pub inhibited: bool,
    /// `repeat`: repeats while the chord is held, at the keyboard's repeat delay and rate (WM.16).
    pub repeat: bool,
    /// Latch the action on press and run it on the matching release.
    pub on_release: bool,
    /// Whether the bind is one of Skarn's defaults or the config's, for `--check-config`.
    pub origin: BindOrigin,
}

/// Where a compiled key binding comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BindOrigin {
    /// Skarn's default set ([`default_binds`]), or the `exit` bind [`compile_binds`] puts back.
    Default,
    /// The config's `[binds]` table.
    #[default]
    Config,
}

impl BindOrigin {
    /// The spelling `--check-config` prints.
    pub fn as_str(&self) -> &'static str {
        match self {
            BindOrigin::Default => "default",
            BindOrigin::Config => "config",
        }
    }
}

impl Keybind {
    /// The chord that runs the binding.
    pub fn chord(&self) -> Chord {
        Chord {
            logo: self.logo,
            ctrl: self.ctrl,
            alt: self.alt,
            shift: self.shift,
            keysym: self.keysym,
        }
    }

    /// Whether the binding matches the modifier state and keysyms of a key press (see
    /// [`Chord::matches`]).
    pub fn matches(&self, mods: &ModifiersState, raw_latin_sym: Option<Keysym>, modified_sym: Keysym) -> bool {
        self.chord().matches(mods, raw_latin_sym, modified_sym)
    }
}

/// A key chord: the four modifiers Skarn tells apart and one key. `[binds]` and applications'
/// global shortcuts ([`crate::portal::shortcuts`]) are both chords, so both match a key press
/// the same way and a conflict between them is plain equality.
///
/// Written `"Super+Shift+E"` ([`parse_chord`]). The canonical form ([`Chord::canonical`]) is
/// what Skarn reports to the portal and the portal stores; [`Chord::describe`] is for people.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub logo: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Lower-case (layout-independent) keysym.
    pub keysym: Keysym,
}

impl Chord {
    /// Whether the chord matches the modifier state and keysyms of a key press.
    ///
    /// The four chord modifiers (Super, Shift, Ctrl, Alt) must match exactly; Caps Lock and
    /// Num Lock are ignored. The key matches when the layout-independent latin keysym
    /// (`raw_latin_sym`, `e` on any layout that has a latin fallback) is the chord's keysym, or
    /// when the modified keysym lowered (`E` with Shift held, `e` otherwise) is. That is what
    /// makes `Super+Shift+E` fire for both `e` and `E` and on non-latin layouts. A keypad key
    /// matches both ways too: `KP_End` is its keysym without modifiers, `KP_1` the one Num Lock
    /// gives it, so `Ctrl+KP_End` fires whatever Num Lock says and `Ctrl+KP_1` only with it on.
    ///
    /// A modifier key (`Super_L`) leaves its own modifier out of the comparison: xkb counts Super
    /// as held while Super_L goes down, and `Super_L` and `Super+Super_L` are one chord.
    pub fn matches(&self, mods: &ModifiersState, raw_latin_sym: Option<Keysym>, modified_sym: Keysym) -> bool {
        let (mut mods, chord) = (*mods, crate::ipc::binds::normalise(*self));
        match crate::ipc::binds::modifier_key(self.keysym) {
            Some(crate::ipc::binds::OwnModifier::Logo) => mods.logo = false,
            Some(crate::ipc::binds::OwnModifier::Ctrl) => mods.ctrl = false,
            Some(crate::ipc::binds::OwnModifier::Alt) => mods.alt = false,
            Some(crate::ipc::binds::OwnModifier::Shift) => mods.shift = false,
            Some(crate::ipc::binds::OwnModifier::None) | None => {}
        }
        mods.logo == chord.logo
            && mods.shift == chord.shift
            && mods.ctrl == chord.ctrl
            && mods.alt == chord.alt
            && (raw_latin_sym == Some(chord.keysym) || keysym_to_lower(modified_sym) == chord.keysym)
    }

    /// Whether the chord's key is a modifier key (`Super_L`): its binding is a tap, which runs
    /// when the key comes up with no other key or button pressed while it was held.
    pub fn is_tap(&self) -> bool {
        crate::ipc::binds::modifier_key(self.keysym).is_some()
    }

    /// The canonical spelling: the modifiers in the order Super, Ctrl, Alt, Shift, then the xkb
    /// name of the (lower-case) keysym, e.g. `Super+Shift+p`, `Ctrl+Alt+Return`. It parses back
    /// to the same chord, and two spellings of one chord have the same canonical form.
    pub fn canonical(&self) -> String {
        self.spell(xkb::keysym_get_name(self.keysym))
    }

    /// The chord for people: the canonical form with a single-character key in upper case, as
    /// keyboards label their keys (`Super+Shift+P`, `Ctrl+Alt+Return`).
    pub fn describe(&self) -> String {
        let name = xkb::keysym_get_name(self.keysym);
        let mut chars = name.chars();
        match (chars.next(), chars.next()) {
            (Some(single), None) => self.spell(single.to_uppercase().collect()),
            _ => self.spell(name),
        }
    }

    /// The modifiers in canonical order, then `key`.
    fn spell(&self, key: String) -> String {
        let modifiers = [
            (self.logo, "Super"),
            (self.ctrl, "Ctrl"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ];
        let mut spelled: Vec<&str> = modifiers
            .into_iter()
            .filter_map(|(held, name)| held.then_some(name))
            .collect();
        spelled.push(&key);
        spelled.join("+")
    }

    /// Whether an application may have the chord as a global shortcut: it holds Super, Ctrl or
    /// Alt, or its key types nothing (F1–F24, an `XF86` media or hardware key, Print, Pause or
    /// Scroll Lock). An application holding a chord gets the key and the focused client does
    /// not, so a chord that types text would make the application a keylogger. Shift alone
    /// does not count: an application holding `Shift+a` … `Shift+z` would swallow every
    /// capital letter the user types and learn when it was typed. `[binds]` are not restricted.
    ///
    /// A modifier or lock key is never the key, whatever the modifiers (`Ctrl+Control_L`,
    /// `Alt+Shift+Shift_L`, `Ctrl+Caps_Lock`, `Ctrl+ISO_Level3_Shift`): the xkb state takes the
    /// key in before a grab sees it, so the grab would match every press of that modifier, and
    /// the press it swallows never tells clients that the modifiers changed. Ctrl+C would type
    /// a plain c, and a Ctrl swallowed on its way up would stay down in the next client.
    pub fn is_safe(&self) -> bool {
        if self.keysym.is_modifier_key() {
            return false;
        }
        let raw = self.keysym.raw();
        self.logo
            || self.ctrl
            || self.alt
            || (keysyms::KEY_F1..=keysyms::KEY_F24).contains(&raw)
            || (0x1008_0000..=0x1008_ffff).contains(&raw)
            || [keysyms::KEY_Print, keysyms::KEY_Pause, keysyms::KEY_Scroll_Lock].contains(&raw)
    }

    /// Whether the chord switches virtual terminals: see [`Chord::vt_switch`].
    pub fn is_vt_switch(&self) -> bool {
        self.vt_switch().is_some()
    }

    /// The virtual terminal the chord switches to, if it does. xkb's standard keymaps turn
    /// `Ctrl+Alt+F1` … `Ctrl+Alt+F12` into the keysyms `XF86Switch_VT_1` … `XF86Switch_VT_12`,
    /// which Skarn handles before any binding sees the key. Super does not change that (the
    /// key type ignores it), Shift does (`Ctrl+Alt+Shift+F1` is `F1`). A chord naming the
    /// switch keysym itself switches too, with any modifiers.
    pub fn vt_switch(&self) -> Option<i32> {
        let raw = self.keysym.raw();
        let vt = if (keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12).contains(&raw) {
            raw - keysyms::KEY_XF86Switch_VT_1
        } else if self.ctrl && self.alt && !self.shift && (keysyms::KEY_F1..=keysyms::KEY_F12).contains(&raw) {
            raw - keysyms::KEY_F1
        } else {
            return None;
        };
        Some(vt as i32 + 1)
    }
}

/// The lower-case form of a keysym (`E` -> `e`, `Cyrillic_U` -> `Cyrillic_u`); keysyms without
/// a case (`Return`, `F2`, `XF86AudioMute`) are returned unchanged.
///
/// Goes through the keysym's Unicode character because xkbcommon 0.8 does not wrap
/// `xkb_keysym_to_lower`; `Keysym::key_char`/`Keysym::from_char` round-trip through the same
/// table, so legacy (latin/cyrillic/greek) keysyms come back as legacy keysyms.
pub fn keysym_to_lower(sym: Keysym) -> Keysym {
    let Some(ch) = sym.key_char() else {
        return sym;
    };
    let mut lower = ch.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(single), None) if single != ch => Keysym::from_char(single),
        _ => sym,
    }
}

/// Parses `"Super+Shift+E"` style chords. Modifier names: `Super`/`Logo`/`Mod4`/`Win`,
/// `Shift`, `Ctrl`/`Control`, `Alt`/`Mod1`/`Meta`, in any case and order; the key is an xkb
/// keysym name (case-insensitive, e.g. `Return`, `e`, `F2`, `XF86AudioMute`, `KP_Add`).
///
/// The XDG shortcuts specification's spelling, which applications use for their global
/// shortcuts, reads the same: `CTRL+ALT+r`, `LOGO+SHIFT+p`. Its `NUM` (Num Lock) is refused, as
/// is Caps Lock: chords ignore both locks, so a chord naming one could never mean what it says.
pub fn parse_chord(chord: &str) -> Result<Chord, String> {
    let trimmed = chord.trim();
    // `Super++` (or a bare `+`) binds the `+` key itself.
    let (modifiers, key_name) = match trimmed.strip_suffix("++") {
        Some(prefix) => (prefix, "plus"),
        None if trimmed == "+" => ("", "plus"),
        None => match trimmed.rsplit_once('+') {
            Some((prefix, key)) => (prefix, key.trim()),
            None => ("", trimmed),
        },
    };
    if key_name.is_empty() {
        return Err(format!("chord {chord:?} has no key"));
    }
    let mut parsed = Chord {
        logo: false,
        ctrl: false,
        alt: false,
        shift: false,
        keysym: Keysym::NoSymbol,
    };
    parse_modifiers(chord, modifiers, &mut parsed)?;
    // xkbcommon's lookup takes a C string and panics on a NUL inside the name.
    let keysym = if key_name.contains('\0') {
        Keysym::NoSymbol
    } else {
        xkb::keysym_from_name(key_name, xkb::KEYSYM_CASE_INSENSITIVE)
    };
    if keysym == Keysym::NoSymbol {
        return Err(format!("chord {chord:?}: unknown key {key_name:?} (not an xkb keysym name)"));
    }
    parsed.keysym = keysym_to_lower(keysym);
    Ok(parsed)
}

/// Sets the modifiers `modifiers` (the part of `chord` before its key, `"Super+Shift"`) names on
/// `parsed`. Shared with pointer chords ([`crate::pointer_binds::parse_pointer_chord`]), so both
/// kinds of chord spell their modifiers alike.
pub(crate) fn parse_modifiers(chord: &str, modifiers: &str, parsed: &mut Chord) -> Result<(), String> {
    for modifier in modifiers.split('+').map(str::trim).filter(|_| !modifiers.is_empty()) {
        match modifier.to_ascii_lowercase().as_str() {
            "super" | "logo" | "mod4" | "win" => parsed.logo = true,
            "shift" => parsed.shift = true,
            "ctrl" | "control" => parsed.ctrl = true,
            "alt" | "mod1" | "meta" => parsed.alt = true,
            "num" | "caps" => return Err(format!("chord {chord:?}: {modifier:?} is a lock, which chords ignore")),
            "" => return Err(format!("chord {chord:?} has an empty modifier")),
            other => return Err(format!("chord {chord:?}: unknown modifier {other:?}")),
        }
    }
    Ok(())
}

/// Parses a `[binds]` entry: its chord ([`parse_chord`]) and what it does, without bind flags.
pub fn parse_keybind(chord: &str, action: Action) -> Result<Keybind, String> {
    parse_bind(chord, action, BindFlags::default())
}

/// Parses a `[binds]` entry with its bind flags (contract A2).
pub fn parse_bind(chord: &str, action: Action, flags: BindFlags) -> Result<Keybind, String> {
    let Chord {
        logo,
        ctrl,
        alt,
        shift,
        keysym,
    } = parse_chord(chord)?;
    Ok(Keybind {
        logo,
        shift,
        ctrl,
        alt,
        keysym,
        action,
        locked: flags.when_locked,
        inhibited: flags.when_inhibited,
        repeat: flags.repeat,
        on_release: flags.on_release,
        origin: BindOrigin::Config,
    })
}

/// The name of the config file inside the config directory.
pub const CONFIG_FILE_NAME: &str = "config.toml";

/// The directory holding the config file (`$XDG_CONFIG_HOME/skarn` or `~/.config/skarn`).
pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("skarn")
}

/// The path of the config file (`$XDG_CONFIG_HOME/skarn/config.toml` or `~/.config/...`).
pub fn config_path() -> PathBuf {
    config_dir().join(CONFIG_FILE_NAME)
}

/// Loads and parses the config file; a missing file yields the defaults.
pub fn load(path: &Path) -> Result<Config, String> {
    load_with_digest(path).map(|(config, _)| config)
}

/// The digest belongs to precisely the bytes parsed, even if an editor replaces the file again
/// before this reload finishes. Output preview persistence uses it to recognise its candidate.
fn load_with_digest(path: &Path) -> Result<(Config, String), String> {
    use sha2::{Digest, Sha256};
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
    parse(&text).map(|config| (config, digest)).map_err(|err| format!("{}: {err}", path.display()))
}

/// Parses config text; errors carry the line and column of the offending token. A key of
/// `[decorations]` set to `""` keeps its default, so `active_background = ""` means what
/// `font = ""` does.
pub fn parse(text: &str) -> Result<Config, String> {
    let located = |err: toml::de::Error| match err.span() {
        Some(span) => {
            let (line, column) = line_column(text, span.start);
            format!("line {line}, column {column}: {}", err.message())
        }
        None => err.message().to_string(),
    };
    let mut document = toml::de::DeTable::parse(text).map_err(located)?;
    if let Some(toml::de::DeValue::Table(decorations)) =
        document.get_mut().get_mut("decorations").map(|value| value.get_mut())
    {
        let empty: Vec<String> = decorations
            .iter()
            .filter(|(_, value)| {
                matches!(value.get_ref(), toml::de::DeValue::String(text) if text.is_empty())
            })
            .map(|(key, _)| key.get_ref().to_string())
            .collect();
        for key in empty {
            decorations.remove(key.as_str());
        }
    }
    // Where each `[binds]` entry is, for the checks serde cannot make: a pointer chord takes a
    // pointer action only, and a pointer action a pointer chord only (contract A34).
    let bind_spans: Vec<(String, std::ops::Range<usize>, std::ops::Range<usize>)> =
        match document.get_ref().get("binds").map(|binds| binds.get_ref()) {
            Some(toml::de::DeValue::Table(binds)) => binds
                .iter()
                .map(|(chord, value)| (chord.get_ref().to_string(), chord.span(), value.span()))
                .collect(),
            _ => Vec::new(),
        };
    // Where each rule of the effect tables is, for `--check-config` and the checks across rules.
    let rule_spans = |key: &str| -> Vec<std::ops::Range<usize>> {
        match document.get_ref().get(key).map(|rules| rules.get_ref()) {
            Some(toml::de::DeValue::Array(rules)) => rules.iter().map(|rule| rule.span()).collect(),
            _ => Vec::new(),
        }
    };
    let (window_spans, layer_spans, panel_spans) =
        (rule_spans("window_rule"), rule_spans("layer_rule"), rule_spans("panel_rule"));
    // The document keeps its spans, so errors still point into `text`.
    let mut config = Config::deserialize(toml::de::Deserializer::from(document)).map_err(located)?;
    let rules = (&config.window_rule, &config.layer_rule, &config.panel_rule);
    if let Err(problem) = crate::effects::config::check_rules(rules.0, rules.1, rules.2) {
        let spans = match problem.table {
            "window_rule" => &window_spans,
            "layer_rule" => &layer_spans,
            _ => &panel_spans,
        };
        let offset = spans.get(problem.index).map_or(0, |span| span.start);
        let (line, column) = line_column(text, offset);
        return Err(format!("line {line}, column {column}: {}: {}", problem.table, problem.message));
    }
    let line_of = |span: &std::ops::Range<usize>| crate::effects::config::SourceLine(line_column(text, span.start).0 as u32);
    for (span, rule) in window_spans.iter().zip(&mut config.window_rule) {
        rule.line = line_of(span);
    }
    for (span, rule) in layer_spans.iter().zip(&mut config.layer_rule) {
        rule.line = line_of(span);
    }
    for (span, rule) in panel_spans.iter().zip(&mut config.panel_rule) {
        rule.line = line_of(span);
    }
    for (chord, chord_span, value_span) in &bind_spans {
        let Some(value) = config.binds.get(chord) else {
            continue;
        };
        if let Err(problem) = crate::pointer_binds::check_bind(chord, value) {
            let (span, message) = match problem {
                crate::pointer_binds::BindProblem::Chord(message) => (chord_span, message),
                crate::pointer_binds::BindProblem::Value(message) => (value_span, message),
            };
            let (line, column) = line_column(text, span.start);
            return Err(format!("line {line}, column {column}: {message}"));
        }
    }
    Ok(config)
}

/// The value at the dotted `key` of `root` (`"general.repeat_rate"`, `"outputs.DP-1.scale"`),
/// for `config-get`. A table key may itself hold dots (a chord of `[binds]`, an output name):
/// at each level the longest run of the remaining parts that names a key wins. `None` when
/// nothing is at that path.
pub fn value_at<'a>(root: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    let parts: Vec<&str> = key.split('.').collect();
    let mut value = root;
    let mut rest = &parts[..];
    while !rest.is_empty() {
        let table = value.as_object()?;
        let (taken, next) = (1..=rest.len())
            .rev()
            .find_map(|len| table.get(&rest[..len].join(".")).map(|next| (len, next)))?;
        value = next;
        rest = &rest[taken..];
    }
    Some(value)
}

/// 1-based line and column of a byte offset.
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rfind('\n').map(|nl| offset - nl - 1).unwrap_or(offset) + 1;
    (line, column)
}

/// Skarn's default key bindings (contract A33), and its two pointer bindings (`Super` + left drag
/// moves, `Super` + right drag resizes, A34, [`crate::pointer_binds`]), as a `[binds]` table: one
/// universal set for a floating compositor that needs nothing but Skarn and a terminal
/// (`$TERMINAL`, else kitty).
/// `config.example.toml`'s `[binds]` lists the same set (a unit test compares them). It is
/// written in the config's own syntax, so the defaults read exactly as a user overrides them.
/// Media keys, a launcher, a lock screen, special workspaces and `Super+0` are the user's to
/// add: nothing here may need Quickshell, a sound server or a particular launcher.
const DEFAULT_BINDS: &str = include_str!("../../settings/data/default-binds.toml");

/// The native panel's default key bindings (S2 contract A5, L2), in the same syntax: a second
/// layer [`compile_binds`] merges after [`DEFAULT_BINDS`] and before `[binds]`, only with
/// `[general] panel = true` (and `default_binds`). None of S1's defaults is on these chords. The
/// media keys fire while the session is locked, the volume keys also repeat. `--check-config`
/// notes a `[binds]` entry on one of these chords ([`panel_default_bind_table`]).
const PANEL_DEFAULT_BINDS: &str = include_str!("../../settings/data/panel-binds.toml");

/// The chord [`compile_binds`] gives `exit` back when nothing else is bound to it.
const EXIT_CHORD: &str = "Super+Shift+E";

/// The table [`DEFAULT_BINDS`] holds, key and pointer chords together. Parsed once: the text is
/// a constant, and the unit tests prove every entry parses.
pub(crate) fn default_bind_table() -> &'static BTreeMap<String, BindValue> {
    static TABLE: OnceLock<BTreeMap<String, BindValue>> = OnceLock::new();
    TABLE.get_or_init(|| parse(DEFAULT_BINDS).expect("the default binds parse").binds)
}

/// Skarn's default key bindings ([`DEFAULT_BINDS`] without its pointer chords, which
/// [`crate::pointer_binds::compile_pointer_binds`] takes), each with [`BindOrigin::Default`] and
/// no flags, in the sorted order of their chord strings. [`compile_binds`] merges `[binds]` over
/// them.
pub fn default_binds() -> Vec<Keybind> {
    static DEFAULTS: OnceLock<Vec<Keybind>> = OnceLock::new();
    DEFAULTS.get_or_init(|| default_keybinds(default_bind_table())).clone()
}

/// The table [`PANEL_DEFAULT_BINDS`] holds, parsed once as [`default_bind_table`] is.
pub(crate) fn panel_default_bind_table() -> &'static BTreeMap<String, BindValue> {
    static TABLE: OnceLock<BTreeMap<String, BindValue>> = OnceLock::new();
    TABLE.get_or_init(|| {
        parse(PANEL_DEFAULT_BINDS)
            .expect("the panel's default binds parse")
            .binds
    })
}

/// The native panel's default key bindings ([`PANEL_DEFAULT_BINDS`]), as [`default_binds`] gives
/// Skarn's: [`BindOrigin::Default`], in the sorted order of their chord strings.
pub fn panel_default_binds() -> Vec<Keybind> {
    static DEFAULTS: OnceLock<Vec<Keybind>> = OnceLock::new();
    DEFAULTS
        .get_or_init(|| default_keybinds(panel_default_bind_table()))
        .clone()
}

/// The key chords of a default table as [`Keybind`]s with [`BindOrigin::Default`].
fn default_keybinds(table: &BTreeMap<String, BindValue>) -> Vec<Keybind> {
    table
        .iter()
        .filter(|(chord, _)| !crate::pointer_binds::is_pointer_chord(chord))
        .map(|(chord, value)| {
            let BindValue::Bind { action, flags } = value else {
                unreachable!("no default bind is \"none\"");
            };
            let mut bind = parse_bind(chord, action.clone(), *flags).expect("a default chord parses");
            bind.origin = BindOrigin::Default;
            bind
        })
        .collect()
}

/// Bindings compiled from a config: Skarn's defaults ([`default_binds`], unless `[general]
/// default_binds = false`), then with `[general] panel = true` the panel's
/// ([`panel_default_binds`], S2 A5) merged over them the same way, with `[binds]` merged over
/// both chord by chord (contract A33). Two
/// spellings of one chord (`super+shift+e`, `Super+Shift+E`) are one chord
/// ([`Chord::canonical`]): an entry replaces the default of its chord and `"none"` removes it.
/// Chords the defaults do not have follow them in the sorted order of the table's keys (as
/// `BTreeMap` keeps them), and binds are matched in the resulting order. Invalid chords are
/// logged and skipped. Pointer chords (`Super+MouseLeft`) are left to
/// [`crate::pointer_binds::compile_pointer_binds`]; a pointer-only action
/// (`move-window-interactive`) on a key chord is a config error ([`parse`]), and is skipped here
/// should a config built in code hold one: pointer binds never go through the key path (contract
/// A34).
///
/// When nothing is bound to `exit` after the merge, `Super+Shift+E = "exit"` is put back
/// (replacing whatever that chord did) and an error is logged, so the compositor can always be
/// left from the keyboard.
pub fn compile_binds(config: &Config) -> Vec<Keybind> {
    let mut binds: Vec<(String, Keybind)> = Vec::new();
    if config.general.default_binds {
        let panel = if config.general.panel {
            panel_default_binds()
        } else {
            Vec::new()
        };
        for bind in default_binds().into_iter().chain(panel) {
            let canonical = bind.chord().canonical();
            match binds.iter().position(|(bound, _)| *bound == canonical) {
                Some(index) => binds[index].1 = bind,
                None => binds.push((canonical, bind)),
            }
        }
    }
    // The chords the table has bound so far, to point out one chord spelt twice.
    let mut configured = BTreeSet::new();
    for (chord, value) in &config.binds {
        if crate::pointer_binds::is_pointer_chord(chord) {
            continue;
        }
        let canonical = match parse_chord(chord) {
            Ok(parsed) => parsed.canonical(),
            Err(err) => {
                error!("ignoring key binding: {err}");
                continue;
            }
        };
        if !configured.insert(canonical.clone()) {
            warn!("[binds] binds {canonical} more than once; {chord:?} is the one that counts");
        }
        let bind = match value {
            BindValue::Unbind => None,
            BindValue::Bind { action, .. } if action.pointer_only() => {
                error!(
                    "ignoring key binding {chord:?}: `{}` is for pointer binds only",
                    action.name()
                );
                continue;
            }
            BindValue::Bind { action, flags } => match parse_bind(chord, action.clone(), *flags) {
                Ok(bind) => Some(bind),
                Err(err) => {
                    error!("ignoring key binding: {err}");
                    continue;
                }
            },
        };
        let existing = binds.iter().position(|(bound, _)| *bound == canonical);
        match (existing, bind) {
            (Some(index), Some(bind)) => binds[index].1 = bind,
            (Some(index), None) => {
                binds.remove(index);
            }
            (None, Some(bind)) => binds.push((canonical, bind)),
            (None, None) => debug!("[binds] unbinds {chord:?}, which had no bind"),
        }
    }
    let mut binds: Vec<Keybind> = binds.into_iter().map(|(_, bind)| bind).collect();
    if !binds.iter().any(|bind| bind.action == Action::EXIT) {
        error!("no key binding is \"exit\"; binding the default {EXIT_CHORD} = \"exit\" again");
        let mut exit = parse_keybind(EXIT_CHORD, Action::EXIT).expect("the exit chord parses");
        exit.origin = BindOrigin::Default;
        binds.retain(|bind| bind.chord() != exit.chord());
        binds.push(exit);
    }
    binds
}

/// Every key binding the compositor runs: [`compile_binds`] and, apart, the switcher's two chords
/// ([`crate::switcher::claim_binds`]) that the key filter tries last.
pub fn compile_all_binds(config: &Config) -> (Vec<Keybind>, Vec<Keybind>) {
    let mut binds = compile_binds(config);
    let switcher = crate::switcher::claim_binds(&mut binds, &config.switcher);
    (binds, switcher)
}

/// Builds the [`std::process::Command`] for `command` and starts it detached from the
/// compositor: its own process group, no stdio, the Wayland environment (`WAYLAND_DISPLAY` is
/// exported by [`Skarn::new`], `XDG_SESSION_TYPE=wayland` is added) and the extra `env` pairs:
/// the desktop variables ([`desktop_env`]), the configured cursor theme and size
/// ([`cursor_env`]) and `DISPLAY` when XWayland is running ([`Skarn::child_env`]). `DISPLAY`
/// is removed first, so a client only ever sees the X server this compositor started: the
/// process environment is never modified at runtime, which would race with the threads the
/// renderer and the font loader run.
///
/// A missing program is an `Err` (never a panic): with `process_group` and no `pre_exec`
/// hook `std` uses `posix_spawn` and reports exec failures as an error. The returned
/// [`Child`] must be kept and reaped ([`Skarn::reap_children`]).
pub fn spawn_command<'a>(
    command: &Command,
    env: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> io::Result<Child> {
    spawn_command_in(command, env, None)
}

/// [`spawn_command`] in the working directory `cwd` (Skarn's own when `None`), for the `spawn`
/// action's `cwd` (02 §9.3). A directory that does not exist is an `Err`, as a missing program is.
pub fn spawn_command_in<'a>(
    command: &Command,
    env: impl IntoIterator<Item = (&'a str, &'a str)>,
    cwd: Option<&Path>,
) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;

    let mut process = match command {
        Command::Shell(line) => {
            let mut process = std::process::Command::new("sh");
            process.arg("-c").arg(line);
            process
        }
        Command::Argv(argv) => {
            let Some((program, args)) = argv.split_first() else {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty spawn command"));
            };
            let mut process = std::process::Command::new(program);
            process.args(args);
            process
        }
    };
    process
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        // A token Skarn inherited is not this Skarn's: a child only sees one Skarn made for it.
        .env_remove("XDG_ACTIVATION_TOKEN")
        .env_remove("DESKTOP_STARTUP_ID")
        .envs(env)
        .process_group(0);
    if let Some(cwd) = cwd {
        process.current_dir(cwd);
    }
    // Nothing of Skarn's own goes with it (`helpers::process::Spawning`).
    let _spawning = crate::helpers::process::about_to_spawn();
    process.spawn()
}

/// The desktop name in `XDG_CURRENT_DESKTOP`, which toolkits and xdg-desktop-portal match their
/// per-desktop settings against (`skarn-portals.conf` routes the portal interfaces to Skarn's
/// backend by it).
pub const DESKTOP_NAME: &str = "skarn";

/// `XDG_CURRENT_DESKTOP` for Skarn's children, given the value Skarn inherited: kept when one of
/// its `:`-separated entries is Skarn's (case-insensitively), so that a user's `skarn:wlroots`
/// still reaches the portals and settings of the desktops listed after it; else just `skarn`,
/// replacing the desktop Skarn happened to be started from.
pub fn current_desktop(inherited: Option<&str>) -> String {
    match inherited {
        Some(list) if list.split(':').any(|entry| entry.eq_ignore_ascii_case(DESKTOP_NAME)) => list.to_owned(),
        _ => DESKTOP_NAME.to_owned(),
    }
}

/// The desktop variables every child gets (spawned programs, the portal, and through the
/// portal the session environment): `XDG_CURRENT_DESKTOP` ([`current_desktop`] of the inherited
/// value), `XDG_SESSION_DESKTOP=skarn` and `XDG_SESSION_TYPE=wayland`. Programs started by a
/// key binding and programs D-Bus starts on demand thus see the same desktop.
pub fn desktop_env(inherited_desktop: Option<&str>) -> [(&'static str, String); 3] {
    [
        ("XDG_CURRENT_DESKTOP", current_desktop(inherited_desktop)),
        ("XDG_SESSION_DESKTOP", DESKTOP_NAME.to_owned()),
        ("XDG_SESSION_TYPE", "wayland".to_owned()),
    ]
}

/// The `XCURSOR_THEME` / `XCURSOR_SIZE` pairs handed to spawned clients for `general`: only
/// the configured values (unset keys leave the inherited environment alone).
pub fn cursor_env(general: &GeneralConfig) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    if let Some(theme) = general.cursor_theme.as_ref().filter(|theme| !theme.is_empty()) {
        env.push(("XCURSOR_THEME", theme.clone()));
    }
    if let Some(size) = general.cursor_size.filter(|size| *size > 0) {
        env.push(("XCURSOR_SIZE", size.to_string()));
    }
    env
}

/// The variable Chromium-based browsers read extra command-line switches from on Linux
/// (`AppendExtraArgumentsToCommandLine` in `chrome/app/chrome_main_linux.cc`). Its arguments go
/// after the browser's own, so a switch in it wins over the same switch on the command line.
/// Electron does not read it.
pub const CHROMIUM_FLAGS_ENV: &str = "CHROME_EXTRA_FLAGS";

/// The switch [`chromium_flags`] adds: Chromium tries its Qt 6 shim first, and Qt 5 only when
/// `libqt6_shim.so` or the Qt 6 libraries cannot be loaded. There is no falling back once Qt 6
/// has started: without its Wayland platform plugin (Qt before 6.10 without qt6-wayland) it
/// aborts the browser just as Qt 5 does without qt5-wayland.
pub const PREFER_QT6: &str = "--qt-version=6";

/// `CHROME_EXTRA_FLAGS` for Skarn's children under `[general] chromium_prefer_qt6` (`enabled`),
/// given the value Skarn inherited; `None` when switched off, so that children inherit Skarn's
/// value untouched.
///
/// A Chromium that uses Qt (a profile with the Qt appearance, `--ui-toolkit=qt`) picks its Qt 6
/// shim first only when told so by `--qt-version=6` or when it finds itself on KDE Plasma 6.
/// Everywhere else it loads Qt 5 and passes it `-platform wayland`, which overrides
/// `QT_QPA_PLATFORM`, so without qt5-wayland Qt aborts the browser.
///
/// A `--qt-version` already there that Chromium acts on, 5 or 6 ([`chromium_takes_qt_version`]),
/// is the user's choice, and the value stays as it is. Chromium ignores any other, logging an
/// error, and chooses as if there were none (`--qt-version` without a value, `--qt-version 6`
/// with a blank instead of `=`, `--qt-version=7`), so the switch is added as usual: of switches
/// with the same name the last one wins, which is also why only the last `--qt-version` counts.
///
/// The switch is appended to what Skarn inherited, one blank apart and without blanks around
/// the whole. Where an appended switch would not be one to Chromium it goes elsewhere: in front
/// of a `--`, after which Chromium reads no switch (the rest are URLs to open), and after a quote
/// left open, which would take it in, once that quote is closed. Chromium trims the quotes off
/// either end of an argument, so the closing quote changes nothing else.
pub fn chromium_flags(inherited: Option<&str>, enabled: bool) -> Option<String> {
    if !enabled {
        return None;
    }
    let inherited = inherited.unwrap_or_default();
    let (args, closing) = chromium_args(inherited);
    let end = args.iter().position(|(_, arg)| *arg == "--");
    let chosen = args[..end.unwrap_or(args.len())]
        .iter()
        .rev()
        .find_map(|(_, arg)| chromium_switch(arg).filter(|(name, _)| *name == "qt-version"));
    if chosen.is_some_and(|(_, value)| chromium_takes_qt_version(value)) {
        return Some(inherited.to_owned());
    }
    let flags = format!("{inherited}{closing}");
    let (switches, rest) = flags.split_at(end.map_or(flags.len(), |end| args[end].0));
    // With every quote closed, the blanks at either end belong to no argument.
    let parts = [
        switches.trim_matches(is_chromium_blank),
        PREFER_QT6,
        rest.trim_end_matches(is_chromium_blank),
    ];
    let parts: Vec<&str> = parts.into_iter().filter(|part| !part.is_empty()).collect();
    Some(parts.join(" "))
}

/// Chromium's ASCII blanks (`kWhitespaceASCII`), which separate the arguments of
/// `CHROME_EXTRA_FLAGS`.
fn is_chromium_blank(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ')
}

/// The arguments Chromium makes of `CHROME_EXTRA_FLAGS` (`AppendExtraArgsFromEnvVar`, with
/// `base::StringTokenizer`), each with where its token starts in `flags`, and what closes a
/// quote left open at the end (`""` when none is): its quote character, after one more when a
/// backslash has just escaped the next character. Arguments are split at blanks, except inside
/// `"` or `'` quotes, where a backslash keeps the next character from closing the quote. The
/// quotes stay in the argument: only those at either end of it are trimmed, and then its blanks.
fn chromium_args(flags: &str) -> (Vec<(usize, &str)>, &'static str) {
    let mut args = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, c) in flags.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == open {
                quote = None;
            }
        } else if is_chromium_blank(c) {
            args.extend(start.take().map(|start| (start, &flags[start..index])));
        } else {
            start.get_or_insert(index);
            if c == '"' || c == '\'' {
                quote = Some(c);
            }
        }
    }
    args.extend(start.map(|start| (start, &flags[start..])));
    let args = args
        .into_iter()
        .map(|(start, arg)| (start, arg.trim_matches(['"', '\'']).trim_matches(is_chromium_blank)))
        .collect();
    let closing = match (quote, escaped) {
        (None, _) => "",
        (Some('"'), false) => "\"",
        (Some('"'), true) => "\"\"",
        (Some(_), false) => "'",
        (Some(_), true) => "''",
    };
    (args, closing)
}

/// The name and the value (`""` when it has none) of the switch `arg` is to Chromium's command
/// line (`base/command_line.cc`), which is case-sensitive on Linux: what follows `--` or `-` up
/// to an `=`, and what follows that. `None` when `arg` is no switch.
fn chromium_switch(arg: &str) -> Option<(&str, &str)> {
    let switch = arg
        .strip_prefix("--")
        .or_else(|| arg.strip_prefix('-'))
        .filter(|switch| !switch.is_empty())?;
    Some(switch.split_once('=').unwrap_or((switch, "")))
}

/// Whether Chromium acts on `value` as the value of `--qt-version` (`PreferQt6` in
/// `ui/qt/qt_ui.cc`): it reads it with `base::StringToUint` and takes 5 and 6. That reads
/// decimal digits after an optional `+`, leading zeros too (`06` is 6), and nothing else: no
/// blank, no `-`, nothing past `u32::MAX`. Rust's parser for `u32` takes exactly the same.
fn chromium_takes_qt_version(value: &str) -> bool {
    matches!(value.parse::<u32>(), Ok(5 | 6))
}

/// `CHROME_EXTRA_FLAGS` as Skarn inherited it, read once. [`chromium_flags`] adds to it, and
/// switching `[general] chromium_prefer_qt6` off puts it back ([`export_chromium_flags`]). Skarn
/// never sets the variable in its own environment, so this is never a value it has exported
/// since. One that is not UTF-8 counts as none, as an inherited `XDG_CURRENT_DESKTOP` does.
pub fn inherited_chromium_flags() -> Option<&'static str> {
    static INHERITED: OnceLock<Option<String>> = OnceLock::new();
    INHERITED
        .get_or_init(|| std::env::var(CHROMIUM_FLAGS_ENV).ok())
        .as_deref()
}

/// The variable [`keyring_mark`] sets for Skarn's children under `[general] chromium_keyring`,
/// and its value: the mark GNOME's sessions carried for years, with the value GNOME gave it.
///
/// An Electron application chooses where its secrets go the way Chromium used to (Electron keeps
/// `components/os_crypt/sync`, which Chromium 156 no longer has): by the desktop it finds itself
/// on (`base::nix::GetDesktopEnvironment`), read from `XDG_CURRENT_DESKTOP` first, in which
/// `skarn` is no desktop it knows, then `DESKTOP_SESSION`, then this variable, whose mere presence
/// makes the desktop GNOME. On GNOME the store is the Secret Service (`GNOME_LIBSECRET`: GNOME
/// Keyring, KWallet 6, KeePassXC, whoever owns `org.freedesktop.secrets`). On a desktop it does
/// not know it is none (`BASIC_TEXT`), where `safeStorage` says that no encryption is available,
/// and an application that asks keeps no login: one signs in again at every start. Both were read
/// off Electron 45 (Chromium 156) started by a headless Skarn: `Selected backend for OSCrypt:
/// BASIC_TEXT` without the variable, `GNOME_LIBSECRET` with it. Chromium 156 itself asks the
/// Secret Service on a desktop it does not know as on GNOME (`FreedesktopSecretKeyProvider`), so
/// its browsers gain nothing here.
///
/// An Electron application reads no variable for switches (`--password-store=gnome-libsecret`),
/// so the desktop is the one thing all of them can be told at once. `XDG_CURRENT_DESKTOP` is not
/// the place: Qt, GTK, the portal frontend and every `OnlyShowIn=` go by it. What else goes by
/// the mark is in the guide: Chromium's proxy settings and the default theme of its browsers, and
/// xdg-utils.
pub const KEYRING_ENV: &str = "GNOME_DESKTOP_SESSION_ID";
pub const KEYRING_MARK: &str = "this-is-deprecated";

/// [`KEYRING_ENV`] for Skarn's children under `[general] chromium_keyring` (`enabled`); nothing
/// when switched off, so that children inherit Skarn's environment untouched. A value Skarn
/// inherited is not asked for: whoever reads the variable asks whether it is there, and GNOME
/// only ever set this one.
pub fn keyring_mark(enabled: bool) -> Option<(&'static str, String)> {
    enabled.then(|| (KEYRING_ENV, KEYRING_MARK.to_owned()))
}

/// The environment every child gets ([`Skarn::child_env`]: spawned programs, the portal, and
/// through the portal the session environment), for `general`, the values Skarn inherited and
/// the display XWayland serves once it is up: the desktop variables ([`desktop_env`]), the
/// configured cursor ([`cursor_env`]), `CHROME_EXTRA_FLAGS` when [`chromium_flags`] makes one,
/// the keyring's mark ([`keyring_mark`]), `DISPLAY`, and last `[general] env` (so a
/// `CHROME_EXTRA_FLAGS` or a mark of its own wins).
/// [`Skarn::child_env`] adds the IPC's variables ([`ipc_env`]).
pub fn child_env(
    general: &GeneralConfig,
    inherited_desktop: Option<&str>,
    inherited_chromium_flags: Option<&str>,
    xwayland_display: Option<u32>,
) -> Vec<(&'static str, String)> {
    let mut env = desktop_env(inherited_desktop).to_vec();
    env.extend(cursor_env(general));
    if let Some(flags) = chromium_flags(inherited_chromium_flags, general.chromium_prefer_qt6) {
        env.push((CHROMIUM_FLAGS_ENV, flags));
    }
    env.extend(keyring_mark(general.chromium_keyring));
    if let Some(display) = xwayland_display {
        env.push(("DISPLAY", format!(":{display}")));
    }
    env.extend(general.env.iter().map(|(name, value)| (name.as_str(), value.clone())));
    env
}

/// The IPC's variables for Skarn's children (02 §3.3, contract A16): `SKARN_SOCKET`, the socket's
/// path while the IPC is on, and `SKARN_EXE`, Skarn's executable ([`skarn_exe`]), with which a
/// program Skarn started runs `skarn msg` when Skarn is not on `PATH` (run from a development
/// tree, say). An inherited `SKARN_SOCKET` is never passed on: a child finds this Skarn or none.
pub fn ipc_env(socket: Option<&Path>, exe: Option<&str>) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    if let Some(socket) = socket {
        env.push(("SKARN_SOCKET", socket.to_string_lossy().into_owned()));
    }
    if let Some(exe) = exe {
        env.push(("SKARN_EXE", exe.to_owned()));
    }
    env
}

/// The absolute path of Skarn's executable, read from `/proc/self/exe` once, on first use (the
/// first environment built at startup).
pub fn skarn_exe() -> Option<&'static str> {
    static EXE: OnceLock<Option<String>> = OnceLock::new();
    EXE.get_or_init(|| skarn_exe_from(std::fs::read_link("/proc/self/exe"), &|path| path.exists()))
        .as_deref()
}

/// [`skarn_exe`] from what `/proc/self/exe` read (`link`): the path, without the `" (deleted)"`
/// the kernel appends once the file was replaced when a file exists at the stripped path (a
/// rebuilt binary, which is what a child should run). `None` when the link cannot be read or is
/// not UTF-8.
pub fn skarn_exe_from(link: io::Result<PathBuf>, exists: &dyn Fn(&Path) -> bool) -> Option<String> {
    let path = link.ok()?;
    let path = path.to_str()?;
    match path.strip_suffix(" (deleted)") {
        Some(stripped) if exists(Path::new(stripped)) => Some(stripped.to_owned()),
        _ => Some(path.to_owned()),
    }
}

/// Hands `[general] chromium_prefer_qt6` (`enabled`) to the session environment `supervisor`
/// exports: `CHROME_EXTRA_FLAGS` as [`chromium_flags`] makes it of `inherited`, or, switched off,
/// `inherited` again (`""`, which unsets the variable, when Skarn inherited none), so that no
/// `--qt-version=6` of Skarn's stays behind. Switched off, a variable not in the exported
/// environment of this run is left alone: whatever the shared environment holds for it is not
/// Skarn's. Called with every config applied, before the export is switched on
/// ([`crate::portal::supervisor::apply_env_config`], which then hands the change on); an
/// unchanged value is no change.
///
/// Programs Skarn spawns need nothing of this: each gets [`Skarn::child_env`] as it is when it
/// starts.
pub fn export_chromium_flags(supervisor: &mut Supervisor, inherited: Option<&str>, enabled: bool) {
    let value = match chromium_flags(inherited, enabled) {
        Some(flags) => flags,
        None if supervisor.env_value(CHROMIUM_FLAGS_ENV).is_some() => inherited.unwrap_or_default().to_owned(),
        None => return,
    };
    supervisor.update_env([(CHROMIUM_FLAGS_ENV, value.as_str())]);
}

/// Hands `[general] chromium_keyring` (`enabled`) to the session environment `supervisor`
/// exports: [`KEYRING_ENV`] with [`KEYRING_MARK`], or, switched off, what Skarn inherited
/// (`inherited`, [`inherited_var`]; `""`, which unsets the variable, when it inherited none), so
/// that no mark of Skarn's stays behind. Switched off, a variable not in the exported environment
/// of this run is left alone, as [`export_chromium_flags`] leaves Chromium's flags. Called with
/// every config applied, beside it ([`crate::portal::supervisor::apply_env_config`]); an
/// unchanged value is no change.
pub fn export_keyring_mark(supervisor: &mut Supervisor, inherited: &dyn Fn(&str) -> Option<String>, enabled: bool) {
    let value = match keyring_mark(enabled) {
        Some((_, mark)) => mark,
        None if supervisor.env_value(KEYRING_ENV).is_some() => inherited(KEYRING_ENV).unwrap_or_default(),
        None => return,
    };
    supervisor.update_env([(KEYRING_ENV, value.as_str())]);
}

/// The cursor variables [`cursor_env`] sets.
const CURSOR_VARS: [&str; 2] = ["XCURSOR_THEME", "XCURSOR_SIZE"];

/// The cursor variables Skarn inherited, which a child gets for one `[general]` does not
/// configure. Skarn never sets them in its own environment.
pub fn inherited_cursor_env() -> Vec<(&'static str, String)> {
    CURSOR_VARS
        .into_iter()
        .filter_map(|name| Some((name, std::env::var(name).ok()?)))
        .collect()
}

/// Hands the configured cursor to the session environment `supervisor` exports: the value of
/// each variable `general` configures ([`cursor_env`]), and for one it no longer configures what
/// a child started now gets, its value in `inherited` ([`inherited_cursor_env`], `""`, which
/// unsets it, when it is not there), so that no theme or size of Skarn's stays behind. One not in
/// the exported environment of this run is left alone, as [`export_chromium_flags`] leaves
/// Chromium's flags. Called with every config applied, before the export is switched on
/// ([`crate::portal::supervisor::apply_env_config`], which then hands the changes on); an
/// unchanged value is no change.
pub fn export_cursor(supervisor: &mut Supervisor, general: &GeneralConfig, inherited: &[(&str, String)]) {
    let configured = cursor_env(general);
    let value_in =
        |env: &[(&str, String)], name: &str| env.iter().find(|(key, _)| *key == name).map(|(_, value)| value.clone());
    for name in CURSOR_VARS {
        let value = match value_in(&configured, name) {
            Some(value) => value,
            None if supervisor.env_value(name).is_some() => value_in(inherited, name).unwrap_or_default(),
            None => continue,
        };
        supervisor.update_env([(name, value.as_str())]);
    }
}

/// Puts back, in the session environment `supervisor` exports, each variable of `[general] env`
/// that `general` no longer sets: to the value Skarn inherited (`inherited`, [`inherited_var`]),
/// or `""`, which unsets it. One not in the exported environment of this run is left alone. The
/// variables `general` does set reach the export with the rest of the session environment
/// ([`child_env`], [`crate::portal::supervisor::apply_env_config`]), and are put back at exit
/// like every exported variable. Called with every config applied, beside [`export_cursor`].
pub fn export_env(supervisor: &mut Supervisor, general: &GeneralConfig, inherited: &dyn Fn(&str) -> Option<String>) {
    let names: Vec<&'static str> = ENV_NAMES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .copied()
        .collect();
    for name in names {
        if general.env.keys().any(|configured| configured.as_str() == name) {
            continue;
        }
        let Some(current) = supervisor.env_value(name) else {
            continue;
        };
        let value = inherited(name).unwrap_or_default();
        if current != value {
            supervisor.update_env([(name, value.as_str())]);
        }
    }
}

/// The value of `name` Skarn inherited. Skarn never changes its own environment after startup
/// (but for `WAYLAND_DISPLAY`, which `[general] env` cannot set), so this is what it found.
pub fn inherited_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Reaps the exited children of `children` with `try_wait`, keeping the running ones.
/// Returns how many were reaped. Exit statuses are logged: debug for success, info for one
/// that was asked to end (`SIGTERM`, which Skarn itself sends when it exits,
/// [`ask_children_to_end`]), warn otherwise.
pub fn reap_children(children: &mut Vec<Child>) -> usize {
    use std::os::unix::process::ExitStatusExt;
    let before = children.len();
    children.retain_mut(|child| match child.try_wait() {
        Ok(None) => true,
        Ok(Some(status)) => {
            if status.success() {
                tracing::debug!(pid = child.id(), "child exited");
            } else if status.signal() == Some(libc::SIGTERM) {
                info!(pid = child.id(), "child ended when asked to");
            } else {
                warn!(pid = child.id(), %status, "child exited");
            }
            false
        }
        Err(err) => {
            warn!(pid = child.id(), "cannot wait for child: {err}");
            false
        }
    });
    before - children.len()
}

/// How long the programs Skarn started get to end when Skarn does, before what is left of them
/// is killed ([`ask_children_to_end`], [`end_children_by`]). A browser that saves its session
/// when asked needs a second or so; one that does not answer costs a logout this much.
pub const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

/// How often the main loop looks whether they ended, while it waits for them.
pub const EXIT_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Signals the whole process group of `child`, which it leads ([`spawn_command`]), so that what
/// the program started goes with it. A group that is gone is no error.
fn signal_group(child: &Child, signal: rustix::process::Signal) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

/// Asks `children`, the programs Skarn started and has not reaped, to end, when Skarn itself
/// ends: `SIGTERM` to each one's process group. Returns how many were asked; those that had
/// exited are reaped. [`end_children_by`] ends the wait.
///
/// A program whose display is gone has nothing left to show, and most end by themselves when
/// the connection goes. Not all do. A music player stayed behind without a window, and its
/// stream to the sound card with it, half-way through a negotiation it never finished: after
/// the next login nothing could play. What it leaves running is the session's to end, as a
/// logout does anywhere else. One that is to stay leaves the group (`setsid`).
pub fn ask_children_to_end(children: &mut Vec<Child>) -> usize {
    reap_children(children);
    if !children.is_empty() {
        info!(programs = children.len(), "ending the programs that were started here");
    }
    for child in children.iter() {
        signal_group(child, rustix::process::Signal::TERM);
    }
    children.len()
}

/// Waits until `until` at the latest for `children` to exit, and kills what is left of them
/// then, groups and all. Returns how many had to be killed. Nothing is served meanwhile: the
/// main loop waits by itself while it can ([`EXIT_POLL`]), and what is left for this is the
/// kill, or the whole wait when the loop cannot go on.
pub fn end_children_by(children: &mut Vec<Child>, until: std::time::Instant) -> usize {
    reap_children(children);
    while !children.is_empty() && std::time::Instant::now() < until {
        std::thread::sleep(EXIT_POLL);
        reap_children(children);
    }
    let left = children.len();
    for child in children.iter_mut() {
        warn!(pid = child.id(), "a program did not end when asked: killed");
        signal_group(child, rustix::process::Signal::KILL);
        let _ = child.wait();
    }
    children.clear();
    left
}

/// The cursor theme and size a loaded [`crate::cursor::Cursor`] was built from, kept on
/// [`Skarn`] so a config reload only reloads the cursor when they change.
pub type CursorSelection = (Option<String>, Option<u32>);

/// The cursor selection of `general` (`None` values fall back to the environment when loading).
pub fn cursor_selection(general: &GeneralConfig) -> CursorSelection {
    (
        general.cursor_theme.clone().filter(|theme| !theme.is_empty()),
        general.cursor_size.filter(|size| *size > 0),
    )
}

impl Skarn {
    /// Starts `command` detached (see [`spawn_command`]) with the configured cursor
    /// environment, reaping exited children first. Failures (a missing program, a typo in a
    /// bind) are logged; the compositor keeps running.
    pub fn spawn(&mut self, command: &Command) {
        if let Err(err) = self.spawn_in(command, None, &[]) {
            error!(command = %command, "failed to spawn: {err}");
        }
    }

    /// [`Skarn::spawn`] in the working directory `cwd`, with `env` over the child environment
    /// (the `spawn` action's `cwd` and `env`, 02 §9.3). Answers the child's pid, or why it could
    /// not be started, which the caller reports.
    pub fn spawn_in(&mut self, command: &Command, cwd: Option<&Path>, env: &[(&str, &str)]) -> io::Result<u32> {
        self.reap_children();
        let base = self.spawn_env();
        let base = base.iter().map(|(key, value)| (*key, value.as_str()));
        let child = spawn_command_in(command, base.chain(env.iter().copied()), cwd)?;
        let pid = child.id();
        info!(pid, command = %command, "spawned");
        self.children.push(child);
        Ok(pid)
    }

    /// The environment given to spawned clients and the portal ([`child_env`]): the desktop
    /// variables, the cursor theme and size, `CHROME_EXTRA_FLAGS`, the keyring's mark for
    /// Chromium and Electron ([`keyring_mark`]), `DISPLAY` when XWayland is
    /// running, `[general] env`, and the IPC's `SKARN_SOCKET` (while it is on) and `SKARN_EXE`
    /// ([`ipc_env`]).
    pub fn child_env(&self) -> Vec<(&'static str, String)> {
        let inherited_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let display = self.xwayland.as_ref().and_then(|state| state.display);
        let mut env = child_env(
            &self.config.general,
            inherited_desktop.as_deref(),
            inherited_chromium_flags(),
            display,
        );
        env.extend(ipc_env(self.ipc.path(), skarn_exe()));
        env
    }

    /// The environment of a program Skarn starts itself ([`Skarn::spawn`]: binds, `[general]
    /// startup`, the IPC's `spawn`): [`Skarn::child_env`] and a fresh, granted xdg-activation
    /// token as `XDG_ACTIVATION_TOKEN` and `DESKTOP_STARTUP_ID`
    /// ([`crate::activation::activation_env`]), with which the program's first window is
    /// activated (01 §12.2). The portal gets [`Skarn::child_env`] only: it activates nothing.
    pub fn spawn_env(&mut self) -> Vec<(&'static str, String)> {
        let mut env = self.child_env();
        let token = self.activation.child_token();
        env.extend(crate::activation::activation_env(&token));
        env
    }

    /// Reaps exited children (called once per main-loop turn and before every spawn), the
    /// portal supervisor's environment exports included.
    pub fn reap_children(&mut self) {
        reap_children(&mut self.children);
        self.portal.supervisor.reap();
    }

    /// Applies the input-related parts of `config`: key bindings, keyboard repeat, cursor
    /// theme/size. Output settings are applied by [`crate::state::Skarn::apply_config`].
    pub fn apply_input_config(&mut self, config: &Config) {
        (self.binds, self.switcher_binds) = compile_all_binds(config);
        self.pointer_binds = crate::pointer_binds::compile_pointer_binds(config);
        self.trigger_binds = crate::gestures::compile_trigger_binds(config);
        info!(
            binds = self.binds.len() + self.switcher_binds.len(),
            pointer_binds = self.pointer_binds.len(),
            trigger_binds = self.trigger_binds.len(),
            "key bindings applied"
        );
        // Skarn's own bindings win: an application's global shortcut on a chord they use now is
        // rejected.
        self.portal.grabs.revalidate(&self.binds, self.clock.now().into());
        // And over the IPC's runtime binds (02 §16).
        self.ipc_revalidate_client_binds();

        let general = &config.general;
        if general.repeat_delay < 0 || general.repeat_rate < 0 {
            warn!(
                delay = general.repeat_delay,
                rate = general.repeat_rate,
                "ignoring negative keyboard repeat settings"
            );
        } else if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.change_repeat_info(general.repeat_rate, general.repeat_delay);
        }
        self.apply_keyboard_layout(general);

        self.apply_cursor_config(general);
        self.apply_pointer_config(&config.input);
        self.synthetic_set_virtual_devices(config.input.virtual_devices);
        self.ime_set_enabled(config.input.input_method);
        self.shortcuts_inhibit_refresh();
        self.night_light_apply_config();
    }

    /// Applies `[input]` to every pointing device currently attached (a device plugged in
    /// later is configured when it appears, see `crate::backend`).
    pub fn apply_pointer_config(&mut self, config: &InputConfig) {
        self.scroll_factors.clear();
        let mut touchpads = 0;
        for device in self.backend.pointers.iter_mut() {
            let settings = apply_device_config(device, config);
            touchpads += usize::from(settings.touchpad.is_some());
            if settings.scroll_factor != 1.0 {
                self.scroll_factors.insert(device.name().into_owned(), settings.scroll_factor);
            }
        }
        for device in self.backend.absolutes.iter_mut() {
            if let Some(kind) = devices::absolute_kind(device) {
                let settings = devices::absolute_settings(config, &device.name(), kind);
                devices::apply_absolute_settings(device, settings);
            }
        }
        info!(
            profile = config.accel_profile.as_str(),
            speed = config.speed(),
            devices = self.backend.pointers.len(),
            touchpads,
            own = config.devices.len(),
            "pointing devices configured"
        );
    }

    /// What the device called `name` scrolls is multiplied by (`scroll_factor`); 1 for a device
    /// Skarn did not configure (a virtual pointer, a script's scroll).
    pub fn scroll_factor(&self, name: &str) -> f64 {
        self.scroll_factors.get(name).copied().unwrap_or(1.0)
    }

    /// Compiles and installs the keymap for `[general] keyboard_layout` and friends (the
    /// system's layout when they are unset). A layout xkb cannot compile is logged and the
    /// previous keymap stays: an unusable keyboard would leave no way to fix the config.
    fn apply_keyboard_layout(&mut self, general: &GeneralConfig) {
        let settings = keyboard::settings(general);
        if self.keyboard_settings == settings {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let config = settings.xkb_config();
        if let Err(err) = keyboard.set_xkb_config(self, config) {
            error!("keeping the previous keyboard layout: {} cannot be compiled ({err})", settings.describe());
            return;
        }
        info!("keyboard layout: {}", settings.describe());
        self.keyboard_settings = settings;
        self.synthetic.forget_virtual_keymap();
        self.remote_keymap_changed();
    }

    /// Reloads the cursor when the configured theme or size differs from the loaded one
    /// ([`Skarn::cursor_selection`]). The process environment is never touched: the theme is
    /// passed to [`crate::cursor::Cursor::load_theme`] directly, to clients through
    /// [`cursor_env`] and to the session environment by [`Skarn::apply_config`]
    /// ([`export_cursor`]).
    fn apply_cursor_config(&mut self, general: &GeneralConfig) {
        let wanted = cursor_selection(general);
        if self.cursor_selection == wanted {
            return;
        }
        self.backend.cursor = crate::cursor::Cursor::load_theme(wanted.0.as_deref(), wanted.1);
        self.cursor_selection = wanted;
        self.update_xwayland_cursor();
        self.schedule_repaint_all();
    }

    /// The effective config as JSON, for `config-get` (02 §8.2, contract A27): the file after
    /// defaults, in its own spellings. `outputs` also holds, for every output there is now, the
    /// configuration it runs with ([`Skarn::output_config`]: its entry, else `"*"`, else the
    /// defaults, with its `configure-output` override), so `outputs.DP-1.scale` answers for an
    /// output the file does not name.
    pub fn effective_config(&self) -> Result<serde_json::Value, String> {
        let mut value = serde_json::to_value(&self.config).map_err(|err| err.to_string())?;
        let names: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        if let Some(outputs) = value.get_mut("outputs").and_then(serde_json::Value::as_object_mut) {
            for name in names {
                let output = serde_json::to_value(self.output_config(&name)).map_err(|err| err.to_string())?;
                outputs.insert(name, output);
            }
        }
        Ok(value)
    }

    /// `config-get`: its reply (`{value}`) holding the whole effective config, or the value at
    /// one dotted key of it (`invalid-params` naming the key when there is none).
    pub fn config_get(&self, key: Option<&str>) -> Result<serde_json::Value, skarn_ipc::ErrorBody> {
        use skarn_ipc::{request::ConfigGetReply, ErrorBody, ErrorCode};
        let internal = |err: String| ErrorBody::new(ErrorCode::InternalError, format!("cannot serialise the config: {err}"));
        let config = self.effective_config().map_err(internal)?;
        let value = match key {
            None => config,
            Some(key) => value_at(&config, key).cloned().ok_or_else(|| {
                ErrorBody::new(ErrorCode::InvalidParams, format!("the config has no key `{key}`"))
                    .with_data(serde_json::json!({ "key": key }))
            })?,
        };
        serde_json::to_value(ConfigGetReply { value }).map_err(|err| internal(err.to_string()))
    }

    /// Reloads the config file and applies it (used by the file watcher and the
    /// `reload-config` action). A parse error is logged and the old config stays in effect.
    pub fn reload_config(&mut self) {
        let _ = self.try_reload_config();
    }

    /// [`Skarn::reload_config`], answering whether the file loaded: the `reload-config` action
    /// replies with it (`config-error` with the parse error when it did not).
    pub fn try_reload_config(&mut self) -> Result<(), String> {
        let path = config_path();
        let result = match load_with_digest(&path) {
            Ok((config, digest)) => {
                self.output_preview_config_loaded(&digest);
                let old = std::mem::replace(&mut self.config, config.clone());
                // A reload goes back to the file: `configure-output` overrides are forgotten
                // (02 I31). A file that fails to load keeps them, as it keeps everything else.
                self.backend.output_overrides.clear();
                // Before the environment is applied, which carries `SKARN_SOCKET`.
                self.ipc_apply_config(&config.ipc);
                self.apply_config(&config);
                self.apply_panel_config(&old, &config);
                self.apply_input_config(&config);
                // `[capture] indicator` shows or hides it at once.
                self.ui_sharing_changed();
                info!(path = %path.display(), "config reloaded");
                Ok(())
            }
            Err(err) => {
                error!("config not reloaded, keeping the previous one: {err}");
                Err(err)
            }
        };
        self.on_config_reloaded(&result);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skarn_ipc::OutputRef;

    fn mods(logo: bool, shift: bool, ctrl: bool, alt: bool) -> ModifiersState {
        ModifiersState {
            logo,
            shift,
            ctrl,
            alt,
            ..ModifiersState::default()
        }
    }

    fn exit() -> Action {
        Action::Exit {}
    }

    #[test]
    fn pointer_acceleration_parses_and_is_bounded() {
        let config = parse("[input]\naccel_profile = \"flat\"\naccel_speed = 0.0\n").unwrap();
        assert_eq!(config.input.accel_profile, PointerAccel::Flat);
        assert_eq!(config.input.accel_profile.profile(), AccelProfile::Flat);
        assert_eq!(config.input.speed(), 0.0);

        // The default is no acceleration: the pointer follows the device 1:1.
        let default = Config::default();
        assert_eq!(default.input.accel_profile, PointerAccel::Flat);
        assert_eq!(default.input.speed(), 0.0);
        assert_eq!(parse("").unwrap().input, default.input);

        // libinput only takes -1..=1, and a malformed speed must not reach it.
        assert_eq!(parse("[input]\naccel_speed = 4.0\n").unwrap().input.speed(), 1.0);
        assert_eq!(parse("[input]\naccel_speed = -9.5\n").unwrap().input.speed(), -1.0);
        assert_eq!(parse("[input]\naccel_speed = nan\n").unwrap().input.speed(), 0.0);

        assert_eq!(parse("[input]\naccel_profile = \"linear\"\n").unwrap().input.accel_profile, PointerAccel::Flat);
        assert_eq!(parse("[input]\naccel_profile = \"adaptive\"\n").unwrap().input.accel_profile, PointerAccel::Adaptive);
        assert!(parse("[input]\naccel_profile = \"turbo\"\n").is_err());
        assert!(parse("[input]\nspeed = 1\n").is_err(), "unknown keys are rejected");
    }

    #[test]
    fn virtual_devices_default_on_and_parse() {
        assert!(Config::default().input.virtual_devices, "wtype and wlrctl work out of the box");
        assert!(parse("[input]\n").unwrap().input.virtual_devices);
        let off = parse("[input]\nvirtual_devices = false\n").unwrap().input;
        assert!(!off.virtual_devices);
        assert_eq!(off.accel_profile, PointerAccel::Flat, "the other keys keep their defaults");
        assert!(parse("[input]\nvirtual_devices = \"yes\"\n").is_err());
    }

    #[test]
    fn shortcuts_inhibit_defaults_on_and_parses() {
        assert!(
            Config::default().input.shortcuts_inhibit,
            "virtual machines get the keyboard"
        );
        assert!(parse("[input]\n").unwrap().input.shortcuts_inhibit);
        let off = parse("[input]\nshortcuts_inhibit = false\n").unwrap().input;
        assert!(!off.shortcuts_inhibit);
        assert!(off.virtual_devices, "the other keys keep their defaults");
        assert!(parse("[input]\nshortcuts_inhibit = 1\n").is_err());
    }

    #[test]
    fn capture_table_parses_and_defaults_to_direct_capture_with_an_indicator() {
        // Without [capture], unsandboxed tools capture directly and sharing is shown.
        let default = Config::default().capture;
        assert_eq!(default.clients, CapturePolicy::Unsandboxed);
        assert!(default.indicator);
        assert_eq!(parse("").unwrap().capture, default);
        assert_eq!(parse("[capture]\n").unwrap().capture, default);

        let config = parse("[capture]\nclients = \"portal\"\nindicator = false\n").unwrap();
        assert_eq!(config.capture.clients, CapturePolicy::Portal);
        assert!(!config.capture.indicator);
        assert_eq!(
            parse("[capture]\nclients = \"unsandboxed\"\n").unwrap().capture.clients,
            CapturePolicy::Unsandboxed
        );

        assert!(parse("[capture]\nclients = \"everyone\"\n").is_err());
        assert!(parse("[capture]\nclients = \"Portal\"\n").is_err(), "spellings are lower-case");
        assert!(parse("[capture]\nindicator = \"yes\"\n").is_err());
        assert!(parse("[capture]\npolicy = \"portal\"\n").is_err(), "unknown keys are rejected");
    }

    #[test]
    fn window_previews_are_not_sharing_unless_asked() {
        assert!(!Config::default().capture.indicator_previews);
        assert!(parse("[capture]\nindicator_previews = true\n").unwrap().capture.indicator_previews);
        assert!(parse("[capture]\nindicator_previews = 1\n").is_err());
    }

    #[test]
    fn the_portal_runs_unless_switched_off() {
        assert!(Config::default().general.portal);
        assert!(parse("[general]\n").unwrap().general.portal);
        assert!(!parse("[general]\nportal = false\n").unwrap().general.portal);
        assert!(Config::default().general.export_environment);
        assert!(!parse("[general]\nexport_environment = false\n").unwrap().general.export_environment);
        assert!(parse("[general]\nportal = \"no\"\n").is_err());
    }

    #[test]
    fn children_are_told_the_desktop_is_skarn() {
        assert_eq!(current_desktop(None), "skarn");
        assert_eq!(current_desktop(Some("")), "skarn");
        assert_eq!(current_desktop(Some("skarn")), "skarn");
        // The desktop Skarn happened to be started from is replaced.
        assert_eq!(current_desktop(Some("GNOME")), "skarn");
        assert_eq!(current_desktop(Some("KDE:GNOME")), "skarn");
        // A list naming Skarn in any position and case is the user's choice and stays.
        assert_eq!(current_desktop(Some("skarn:wlroots")), "skarn:wlroots");
        assert_eq!(current_desktop(Some("wlroots:Skarn")), "wlroots:Skarn");
        assert_eq!(current_desktop(Some("SKARN")), "SKARN");
        // Whole entries only.
        assert_eq!(current_desktop(Some("skarnish:wlroots")), "skarn");
        assert_eq!(current_desktop(Some("wlroots:skarn-dev")), "skarn");

        assert_eq!(
            desktop_env(Some("GNOME")),
            [
                ("XDG_CURRENT_DESKTOP", "skarn".to_string()),
                ("XDG_SESSION_DESKTOP", "skarn".to_string()),
                ("XDG_SESSION_TYPE", "wayland".to_string()),
            ]
        );
        assert_eq!(desktop_env(Some("skarn:wlroots"))[0].1, "skarn:wlroots");
    }

    #[test]
    fn chromium_is_told_to_prefer_qt6_unless_it_was_told_a_version() {
        let flags = |inherited: Option<&str>| chromium_flags(inherited, true);
        // Nothing inherited, or only blanks.
        assert_eq!(flags(None).as_deref(), Some("--qt-version=6"));
        assert_eq!(flags(Some("")).as_deref(), Some("--qt-version=6"));
        assert_eq!(flags(Some(" \t\n\r\u{b}\u{c}")).as_deref(), Some("--qt-version=6"));
        // Other flags stay, one blank before the switch and none around the whole.
        assert_eq!(
            flags(Some("--enable-features=TouchpadOverscrollHistoryNavigation")).as_deref(),
            Some("--enable-features=TouchpadOverscrollHistoryNavigation --qt-version=6")
        );
        assert_eq!(
            flags(Some("  --a \t --b\n")).as_deref(),
            Some("--a \t --b --qt-version=6")
        );

        // A version the user chose and Chromium acts on, however it reads it: the last one of
        // them wins, and one after a `--` is no switch.
        for inherited in [
            "--qt-version=5",
            "--qt-version=6",
            "--qt-version=06",
            "--qt-version=+5",
            "--qt-version=0000006",
            "--foo --qt-version=5 --bar",
            "-qt-version=5",
            "'--qt-version=5'",
            "\"--qt-version=5\"",
            " \" --qt-version=5\" ",
            "--foo\t--qt-version=5\n",
            "--qt-version=7 --qt-version=5",
            "--qt-version=6 -- --qt-version=7",
            "--qt-version=6'",
        ] {
            assert_eq!(flags(Some(inherited)).as_deref(), Some(inherited), "{inherited:?}");
        }

        // A version Chromium ignores, logging an error, is no choice: the switch is added after
        // it and wins. A blank instead of `=` leaves the switch without a value.
        for inherited in [
            "--qt-version",
            "--qt-version=",
            "--qt-version 6",
            "--qt-version=7",
            "--qt-version=4",
            "--qt-version=0",
            "--qt-version=abc",
            "--qt-version=6.0",
            "--qt-version=-6",
            "--qt-version=0x6",
            "\"--qt-version= 6\"",
            "--qt-version=4294967302",
            "--qt-version=5 --qt-version=7",
        ] {
            assert_eq!(
                flags(Some(inherited)),
                Some(format!("{inherited} --qt-version=6")),
                "{inherited:?}"
            );
        }

        // Only an argument that is that switch counts: not a longer name, another case (the
        // command line is case-sensitive on Linux), text inside a quoted value (quotes keep
        // blanks and escaped quotes), nor an argument after the `--` that ends the switches.
        for inherited in [
            "--qt-version-foo=1",
            "--qt-versions=5",
            "--QT-VERSION=5",
            "---qt-version=5",
            "qt-version=5",
            "--user-agent=\"Mozilla/5.0 --qt-version=5\"",
            "\"--user-agent=a --qt-version=5\"",
            "--user-agent='a \\' --qt-version=5'",
        ] {
            assert_eq!(
                flags(Some(inherited)),
                Some(format!("{inherited} --qt-version=6")),
                "{inherited:?}"
            );
        }

        // After `--` Chromium reads no switch (the rest are URLs to open): the switch goes in
        // front of it, and so after any other before it.
        assert_eq!(
            flags(Some("-- --qt-version=5")).as_deref(),
            Some("--qt-version=6 -- --qt-version=5")
        );
        assert_eq!(flags(Some("  --a\t-- b  ")).as_deref(), Some("--a --qt-version=6 -- b"));
        assert_eq!(
            flags(Some("--qt-version=7 -- --qt-version=5")).as_deref(),
            Some("--qt-version=7 --qt-version=6 -- --qt-version=5")
        );
        // A quote left open would take the switch in: it is closed first, with one more quote
        // after a backslash, which escapes the next character. To Chromium the arguments are
        // the same but for the switch.
        let args = |flags: &str| {
            let (args, closing) = chromium_args(flags);
            let args: Vec<String> = args.into_iter().map(|(_, arg)| arg.to_owned()).collect();
            (args, closing)
        };
        for (inherited, expected) in [
            (" --user-agent=\"a b ", "--user-agent=\"a b \" --qt-version=6"),
            ("--a 'b c", "--a 'b c' --qt-version=6"),
            ("--user-agent='a\\", "--user-agent='a\\'' --qt-version=6"),
            ("--user-agent=\"a ' ", "--user-agent=\"a ' \" --qt-version=6"),
            ("--qt-version=\"7", "--qt-version=\"7\" --qt-version=6"),
            ("-- \"a", "--qt-version=6 -- \"a\""),
        ] {
            let flags = flags(Some(inherited)).unwrap();
            assert_eq!(flags, expected, "{inherited:?}");
            let (before, _) = args(inherited);
            let (after, closing) = args(&flags);
            assert_eq!(closing, "", "{flags:?} leaves no quote open");
            let before_end = before.iter().position(|arg| arg == "--").unwrap_or(before.len());
            let after_end = after.iter().position(|arg| arg == "--").unwrap_or(after.len());
            assert_eq!(after[..after_end].last().map(String::as_str), Some("--qt-version=6"));
            assert_eq!(after[..after_end - 1], before[..before_end], "{inherited:?}");
            assert_eq!(after[after_end..], before[before_end..], "{inherited:?}");
        }

        // Switched off, children inherit Skarn's value untouched.
        assert_eq!(chromium_flags(None, false), None);
        assert_eq!(chromium_flags(Some("--foo"), false), None);
        assert_eq!(chromium_flags(Some("--qt-version=5"), false), None);
    }

    #[test]
    fn chromium_arguments_are_split_as_chromium_splits_them() {
        assert_eq!(chromium_args(""), (vec![], ""));
        assert_eq!(chromium_args(" --a  --b=c\t"), (vec![(1, "--a"), (6, "--b=c")], ""));
        assert_eq!(
            chromium_args("--a=\"b c\" 'd e'"),
            (vec![(0, "--a=\"b c"), (10, "d e")], "")
        );
        assert_eq!(
            chromium_args("--a=\"b \\\" c\" d"),
            (vec![(0, "--a=\"b \\\" c"), (13, "d")], "")
        );
        assert_eq!(chromium_args("--a='b\"c' d"), (vec![(0, "--a='b\"c"), (10, "d")], ""));
        // A quote left open, and what closes it.
        assert_eq!(chromium_args("--a=\"b c"), (vec![(0, "--a=\"b c")], "\""));
        assert_eq!(chromium_args("x 'a"), (vec![(0, "x"), (2, "a")], "'"));
        assert_eq!(chromium_args("--a='b \\"), (vec![(0, "--a='b \\")], "''"));
        assert_eq!(chromium_args("\"a\\"), (vec![(0, "a\\")], "\"\""));
        assert_eq!(chromium_args("\"a\\\\"), (vec![(0, "a\\\\")], "\""));

        assert_eq!(chromium_switch("--qt-version=6"), Some(("qt-version", "6")));
        assert_eq!(chromium_switch("-qt-version"), Some(("qt-version", "")));
        assert_eq!(chromium_switch("--qt-version="), Some(("qt-version", "")));
        assert_eq!(chromium_switch("--a=b=c"), Some(("a", "b=c")));
        assert_eq!(chromium_switch("--"), None);
        assert_eq!(chromium_switch("-"), None);
        assert_eq!(chromium_switch("https://example.org"), None);

        // `base::StringToUint`, then 5 or 6.
        for value in ["5", "6", "06", "+6", "0000000005"] {
            assert!(chromium_takes_qt_version(value), "{value:?}");
        }
        for value in [
            "", "0", "4", "7", "56", "-6", "-0", "+", "++6", "+-6", " 6", "6 ", "6.0", "0x6", "6a", "\u{666}",
        ] {
            assert!(!chromium_takes_qt_version(value), "{value:?}");
        }
        // Past `u32::MAX`, rather than wrapped round to 5 or 6.
        for value in [(1u64 << 32) + 5, (1u64 << 32) + 6] {
            assert!(!chromium_takes_qt_version(&value.to_string()), "{value}");
        }
    }

    #[test]
    fn fullscreen_unfocus_defaults_to_lower_and_takes_its_three_words() {
        assert_eq!(Config::default().general.fullscreen_unfocus, FullscreenUnfocus::Lower);
        assert_eq!(parse("[general]\n").unwrap().general.fullscreen_unfocus, FullscreenUnfocus::Lower);
        for (word, mode) in [
            ("lower", FullscreenUnfocus::Lower),
            ("minimize", FullscreenUnfocus::Minimize),
            ("keep", FullscreenUnfocus::Keep),
        ] {
            let config = parse(&format!("[general]\nfullscreen_unfocus = \"{word}\"\n")).unwrap();
            assert_eq!(config.general.fullscreen_unfocus, mode);
            assert_eq!(mode.as_str(), word);
        }
        assert!(parse("[general]\nfullscreen_unfocus = \"hide\"\n").is_err());
        assert!(parse("[general]\nfullscreen_unfocus = true\n").is_err());
    }

    #[test]
    fn children_get_the_chromium_flags_unless_switched_off() {
        assert!(Config::default().general.chromium_prefer_qt6);
        assert!(parse("[general]\n").unwrap().general.chromium_prefer_qt6);
        assert!(
            !parse("[general]\nchromium_prefer_qt6 = false\n")
                .unwrap()
                .general
                .chromium_prefer_qt6
        );
        assert!(parse("[general]\nchromium_prefer_qt6 = \"yes\"\n").is_err());

        let on = GeneralConfig::default();
        let off = GeneralConfig {
            chromium_prefer_qt6: false,
            ..GeneralConfig::default()
        };
        let flags = |env: &[(&str, String)]| {
            env.iter()
                .filter(|(name, _)| *name == "CHROME_EXTRA_FLAGS")
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>()
        };
        let env = child_env(&on, Some("GNOME"), None, None);
        assert_eq!(flags(&env), ["--qt-version=6"]);
        assert_eq!(
            &env[..3],
            desktop_env(Some("GNOME")),
            "the desktop variables come first"
        );
        assert_eq!(
            flags(&child_env(&on, None, Some("--foo"), Some(1))),
            ["--foo --qt-version=6"]
        );
        // Switched off, the variable is not set at all: children inherit Skarn's.
        assert!(flags(&child_env(&off, None, None, None)).is_empty());
        assert!(flags(&child_env(&off, None, Some("--foo"), Some(1))).is_empty());
        // Next to the cursor, which it leaves alone, and before `DISPLAY` once XWayland is up.
        let cursor = GeneralConfig {
            cursor_size: Some(32),
            ..GeneralConfig::default()
        };
        assert_eq!(
            child_env(&cursor, None, None, Some(1))[3..],
            [
                ("XCURSOR_SIZE", "32".to_string()),
                ("CHROME_EXTRA_FLAGS", "--qt-version=6".to_string()),
                ("GNOME_DESKTOP_SESSION_ID", "this-is-deprecated".to_string()),
                ("DISPLAY", ":1".to_string())
            ]
        );
        assert_eq!(
            child_env(&off, None, None, Some(0))[3..],
            [
                ("GNOME_DESKTOP_SESSION_ID", "this-is-deprecated".to_string()),
                ("DISPLAY", ":0".to_string())
            ]
        );
    }

    #[test]
    fn linear_blending_is_asked_for() {
        assert!(!Config::default().general.linear_blending);
        assert!(!parse("[general]\n").unwrap().general.linear_blending);
        assert!(parse("[general]\nlinear_blending = true\n").unwrap().general.linear_blending);
        assert!(parse("[general]\nlinear_blending = \"linear\"\n").is_err());
    }

    #[test]
    fn children_get_the_keyrings_mark_unless_switched_off() {
        assert!(Config::default().general.chromium_keyring);
        assert!(parse("[general]\n").unwrap().general.chromium_keyring);
        assert!(
            !parse("[general]\nchromium_keyring = false\n")
                .unwrap()
                .general
                .chromium_keyring
        );
        assert!(parse("[general]\nchromium_keyring = \"gnome\"\n").is_err());

        let on = GeneralConfig::default();
        let off = GeneralConfig {
            chromium_keyring: false,
            ..GeneralConfig::default()
        };
        let marks = |env: &[(&str, String)]| {
            env.iter()
                .filter(|(name, _)| *name == KEYRING_ENV)
                .map(|(_, value)| value.clone())
                .collect::<Vec<_>>()
        };
        // The variable Chromium falls back on, with the value GNOME gave it; the desktop's name
        // stays Skarn's.
        assert_eq!((KEYRING_ENV, KEYRING_MARK), ("GNOME_DESKTOP_SESSION_ID", "this-is-deprecated"));
        let env = child_env(&on, None, None, None);
        assert_eq!(marks(&env), [KEYRING_MARK]);
        assert_eq!(env[0], ("XDG_CURRENT_DESKTOP", "skarn".to_string()));
        // Switched off, the variable is not set at all: children inherit Skarn's environment.
        assert!(marks(&child_env(&off, None, None, Some(1))).is_empty());
        // It is its own switch: Chromium's flags stay with theirs.
        assert_eq!(off.chromium_prefer_qt6, on.chromium_prefer_qt6);
        assert!(child_env(&off, None, None, None)
            .iter()
            .any(|(name, _)| *name == "CHROME_EXTRA_FLAGS"));
        // One of `[general] env` comes after it, and so wins in a child and in the export.
        let own = parse("[general.env]\nGNOME_DESKTOP_SESSION_ID = \"mine\"\n").unwrap().general;
        assert_eq!(marks(&child_env(&own, None, None, None)), [KEYRING_MARK, "mine"]);
    }

    #[test]
    fn switching_the_keyrings_mark_off_puts_back_what_skarn_inherited() {
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let session = |general: &GeneralConfig| {
            let mut supervisor = Supervisor::new(general);
            // What `Skarn::refresh_portal_env` builds at startup.
            let env = child_env(general, None, None, None);
            supervisor.update_env(env.iter().map(|(name, value)| (*name, value.as_str())));
            supervisor.take_env();
            supervisor
        };
        let none = |_: &str| None;
        let gnome = |name: &str| (name == KEYRING_ENV).then(|| "inherited".to_string());

        // Nothing inherited: off unsets the variable, and on again sets it.
        let mut supervisor = session(&GeneralConfig::default());
        assert_eq!(supervisor.env_value(KEYRING_ENV), Some(KEYRING_MARK));
        export_keyring_mark(&mut supervisor, &none, true);
        assert!(supervisor.take_env_changes().is_empty(), "unchanged");
        export_keyring_mark(&mut supervisor, &none, false);
        assert_eq!(supervisor.take_env_changes(), pairs(&[(KEYRING_ENV, "")]));
        export_keyring_mark(&mut supervisor, &none, false);
        assert!(supervisor.take_env_changes().is_empty(), "still off");
        export_keyring_mark(&mut supervisor, &none, true);
        assert_eq!(supervisor.take_env_changes(), pairs(&[(KEYRING_ENV, KEYRING_MARK)]));

        // A value Skarn inherited (a session started from GNOME's) comes back as it was.
        let mut supervisor = session(&GeneralConfig::default());
        export_keyring_mark(&mut supervisor, &gnome, false);
        assert_eq!(supervisor.take_env_changes(), pairs(&[(KEYRING_ENV, "inherited")]));

        // Off from the start: nothing of Skarn's to put back, and whatever the shared
        // environment holds is left alone, until it is switched on.
        let off = GeneralConfig {
            chromium_keyring: false,
            ..GeneralConfig::default()
        };
        let mut supervisor = session(&off);
        export_keyring_mark(&mut supervisor, &gnome, false);
        assert!(supervisor.take_env_changes().is_empty());
        assert_eq!(supervisor.env_value(KEYRING_ENV), None);
        export_keyring_mark(&mut supervisor, &gnome, true);
        assert_eq!(supervisor.take_env_changes(), pairs(&[(KEYRING_ENV, KEYRING_MARK)]));
    }

    #[test]
    fn switching_the_chromium_flags_off_puts_back_what_skarn_inherited() {
        let changes = |supervisor: &mut Supervisor| supervisor.take_env_changes();
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let session = |general: &GeneralConfig, inherited: Option<&str>| {
            let mut supervisor = Supervisor::new(general);
            // What `Skarn::refresh_portal_env` builds at startup.
            let env = child_env(general, None, inherited, None);
            supervisor.update_env(env.iter().map(|(name, value)| (*name, value.as_str())));
            supervisor.take_env();
            supervisor
        };

        // Nothing inherited: off unsets the variable, and on again sets it.
        let mut supervisor = session(&GeneralConfig::default(), None);
        assert_eq!(supervisor.env_value("CHROME_EXTRA_FLAGS"), Some("--qt-version=6"));
        export_chromium_flags(&mut supervisor, None, true);
        assert!(changes(&mut supervisor).is_empty(), "unchanged");
        export_chromium_flags(&mut supervisor, None, false);
        assert_eq!(changes(&mut supervisor), pairs(&[("CHROME_EXTRA_FLAGS", "")]));
        export_chromium_flags(&mut supervisor, None, false);
        assert!(changes(&mut supervisor).is_empty(), "still off");
        export_chromium_flags(&mut supervisor, None, true);
        assert_eq!(
            changes(&mut supervisor),
            pairs(&[("CHROME_EXTRA_FLAGS", "--qt-version=6")])
        );

        // An inherited value comes back as it was.
        let mut supervisor = session(&GeneralConfig::default(), Some("--foo"));
        export_chromium_flags(&mut supervisor, Some("--foo"), false);
        assert_eq!(changes(&mut supervisor), pairs(&[("CHROME_EXTRA_FLAGS", "--foo")]));

        // Off from the start: nothing of Skarn's to put back, and whatever the shared
        // environment holds is left alone, until it is switched on.
        let off = GeneralConfig {
            chromium_prefer_qt6: false,
            ..GeneralConfig::default()
        };
        let mut supervisor = session(&off, None);
        export_chromium_flags(&mut supervisor, None, false);
        assert!(changes(&mut supervisor).is_empty());
        assert_eq!(supervisor.env_value("CHROME_EXTRA_FLAGS"), None);
        export_chromium_flags(&mut supervisor, None, true);
        assert_eq!(
            changes(&mut supervisor),
            pairs(&[("CHROME_EXTRA_FLAGS", "--qt-version=6")])
        );
    }

    #[test]
    fn general_env_names_are_checked_where_they_are_written() {
        let config =
            parse("[general]\nenv = { QT_QPA_PLATFORMTHEME = \"qt6ct\", XDG_MENU_PREFIX = \"arch-\" }\n").unwrap();
        let env: Vec<(&str, &str)> = config
            .general
            .env
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(env, [("QT_QPA_PLATFORMTHEME", "qt6ct"), ("XDG_MENU_PREFIX", "arch-")]);
        assert!(parse("[general.env]\nFOO = \"\"\n").is_ok(), "an empty value is a value");

        for reserved in RESERVED_ENV {
            let err = parse(&format!("[general]\nenv = {{ {reserved} = \"x\" }}\n")).unwrap_err();
            assert!(err.starts_with("line 2, column 9:"), "{reserved}: {err}");
            assert!(err.contains("set by Skarn itself"), "{err}");
        }
        let err = parse("[general.env]\nOK = \"1\"\n\"A=B\" = \"x\"\n").unwrap_err();
        assert!(err.starts_with("line 3, column 1:") && err.contains("'='"), "{err}");
        let err = parse("[general.env]\n\"\" = \"x\"\n").unwrap_err();
        assert!(err.starts_with("line 2, column 1:") && err.contains("needs a name"), "{err}");
        let err = parse("[general.env]\nNUL = \"a\\u0000b\"\n").unwrap_err();
        assert!(err.starts_with("line 1, column 1:") && err.contains("NUL"), "{err}");
        assert!(parse("[general]\nenv = { N = 1 }\n").is_err(), "values are strings");

        // One interned string per name, however often it is parsed.
        let a = EnvName::new("SKARN_TEST_INTERNED").unwrap();
        let b = EnvName::new("SKARN_TEST_INTERNED").unwrap();
        assert!(std::ptr::eq(a.as_str(), b.as_str()));
    }

    #[test]
    fn children_get_general_env_last_and_the_ipc_variables() {
        let general = parse("[general.env]\nQT_QPA_PLATFORMTHEME = \"qt6ct\"\n").unwrap().general;
        let env = child_env(&general, None, None, Some(1));
        assert_eq!(
            env[env.len() - 2..],
            [
                ("DISPLAY", ":1".to_string()),
                ("QT_QPA_PLATFORMTHEME", "qt6ct".to_string())
            ]
        );
        assert_eq!(
            ipc_env(Some(Path::new("/run/user/1000/skarn/wayland-1.sock")), Some("/usr/bin/skarn")),
            [
                ("SKARN_SOCKET", "/run/user/1000/skarn/wayland-1.sock".to_string()),
                ("SKARN_EXE", "/usr/bin/skarn".to_string())
            ]
        );
        assert!(ipc_env(None, None).is_empty(), "no socket while the IPC is off");
    }

    #[test]
    fn skarn_exe_is_the_running_binary_without_deleted() {
        let link = |path: &str| Ok(PathBuf::from(path));
        let exists = |path: &Path| path == Path::new("/home/u/skarn/target/debug/skarn");
        // A binary rebuilt in place: the kernel says "(deleted)", the new file is there.
        assert_eq!(
            skarn_exe_from(link("/home/u/skarn/target/debug/skarn (deleted)"), &exists).as_deref(),
            Some("/home/u/skarn/target/debug/skarn")
        );
        // Deleted and not replaced: the path as the kernel gave it.
        assert_eq!(
            skarn_exe_from(link("/opt/skarn (deleted)"), &exists).as_deref(),
            Some("/opt/skarn (deleted)")
        );
        assert_eq!(skarn_exe_from(link("/usr/bin/skarn"), &exists).as_deref(), Some("/usr/bin/skarn"));
        assert_eq!(skarn_exe_from(Err(io::ErrorKind::NotFound.into()), &exists), None);
        // What this process reads is this test binary.
        let exe = skarn_exe().expect("/proc/self/exe");
        assert_eq!(Path::new(exe), std::env::current_exe().unwrap());
    }

    #[test]
    fn general_env_is_exported_and_put_back_when_removed() {
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let with = parse("[general.env]\nSKARN_TEST_EXPORTED = \"on\"\nSKARN_TEST_KEPT = \"k\"\n")
            .unwrap()
            .general;
        let without = parse("[general.env]\nSKARN_TEST_KEPT = \"k\"\n").unwrap().general;
        let mut supervisor = Supervisor::new(&with);
        // What `Skarn::refresh_portal_env` builds at startup: the variables are exported. Only
        // this test's own are kept: `export_env` goes by every name any `[general] env` of this
        // process has had, and the tests beside this one set names Skarn exports itself.
        let env = child_env(&with, None, None, None);
        let own = env.iter().filter(|(name, _)| name.starts_with("SKARN_TEST_"));
        supervisor.update_env(own.map(|(name, value)| (*name, value.as_str())));
        assert_eq!(supervisor.env_value("SKARN_TEST_EXPORTED"), Some("on"));
        supervisor.take_env();

        // Still configured: nothing to put back.
        export_env(&mut supervisor, &with, &|_| None);
        assert_eq!(supervisor.take_env_changes(), pairs(&[]));
        // Removed: back to what Skarn inherited, or unset.
        export_env(&mut supervisor, &without, &|name| (name == "SKARN_TEST_EXPORTED").then(|| "old".into()));
        assert_eq!(supervisor.take_env_changes(), pairs(&[("SKARN_TEST_EXPORTED", "old")]));
        export_env(&mut supervisor, &without, &|_| None);
        assert_eq!(supervisor.take_env_changes(), pairs(&[("SKARN_TEST_EXPORTED", "")]));
        // A name never exported in this run is left alone.
        let mut fresh = Supervisor::new(&without);
        export_env(&mut fresh, &without, &|_| None);
        assert!(fresh.take_env_changes().is_empty());
    }

    #[test]
    fn the_example_config_parses() {
        let config = parse(include_str!("../../config.example.toml")).unwrap();
        assert_eq!(config.capture, CaptureConfig::default());
        assert_eq!(config.ipc, crate::ipc::IpcConfig::default());
        assert_eq!(config.general, GeneralConfig::default());
        assert_eq!(config.input, InputConfig::default());
        // The file chooser copies these defaults and checks them against the example.
        assert_eq!(config.decorations, crate::decor::DecorationsConfig::default());
        // The panel's tables write out their defaults too, with the panel on.
        assert_eq!(config.panel, crate::panel::config::PanelConfig::default());
        assert!(config.general.panel);
    }

    #[test]
    fn parses_modifier_aliases_and_keys() {
        let bind = parse_keybind("Super+Return", exit()).unwrap();
        assert!(bind.logo && !bind.shift && !bind.ctrl && !bind.alt);
        assert_eq!(bind.keysym, Keysym::Return);

        let bind = parse_keybind("Mod4+Control+Mod1+F2", exit()).unwrap();
        assert!(bind.logo && bind.ctrl && bind.alt && !bind.shift);
        assert_eq!(bind.keysym, Keysym::F2);

        let bind = parse_keybind(" logo + SHIFT + e ", exit()).unwrap();
        assert!(bind.logo && bind.shift);
        assert_eq!(bind.keysym, Keysym::e);
        // Upper-case names resolve to the lower-case keysym.
        assert_eq!(parse_keybind("Super+Shift+E", exit()).unwrap().keysym, Keysym::e);
        assert_eq!(parse_keybind("Super+q", exit()).unwrap().keysym, Keysym::q);
        assert_eq!(
            parse_keybind("xf86audiomute", exit()).unwrap().keysym,
            Keysym::XF86_AudioMute
        );
        assert_eq!(parse_keybind("Super++", exit()).unwrap().keysym, Keysym::plus);
    }

    #[test]
    fn rejects_bad_chords() {
        assert!(parse_keybind("", exit()).is_err());
        assert!(parse_keybind("Super+", exit()).is_err());
        assert!(parse_keybind("Super+NoSuchKey", exit()).is_err());
        assert!(parse_keybind("Hyper+E", exit()).is_err());
        assert!(parse_keybind("Super++E", exit()).is_err());
    }

    #[test]
    fn super_shift_e_matches_both_cases_and_foreign_layouts() {
        let bind = parse_keybind("Super+Shift+E", exit()).unwrap();
        // Latin layout, Shift held: raw is `e`, modified is `E`.
        assert!(bind.matches(&mods(true, true, false, false), Some(Keysym::e), Keysym::E));
        // Caps Lock without Shift is not the chord.
        assert!(!bind.matches(&mods(true, false, false, false), Some(Keysym::e), Keysym::E));
        // Non-latin layout with a latin fallback.
        assert!(bind.matches(&mods(true, true, false, false), Some(Keysym::e), Keysym::Cyrillic_U));
        // Non-latin layout without fallback but the modified sym happens to be E.
        assert!(bind.matches(&mods(true, true, false, false), None, Keysym::E));
        // Missing Super, extra Ctrl, wrong key.
        assert!(!bind.matches(&mods(false, true, false, false), Some(Keysym::e), Keysym::E));
        assert!(!bind.matches(&mods(true, true, true, false), Some(Keysym::e), Keysym::E));
        assert!(!bind.matches(&mods(true, true, false, false), Some(Keysym::q), Keysym::Q));
    }

    #[test]
    fn super_return_matches_exactly() {
        let bind = parse_keybind("Super+Return", exit()).unwrap();
        assert!(bind.matches(&mods(true, false, false, false), Some(Keysym::Return), Keysym::Return));
        assert!(!bind.matches(&mods(true, true, false, false), Some(Keysym::Return), Keysym::Return));
        assert!(!bind.matches(&mods(false, false, false, false), Some(Keysym::Return), Keysym::Return));
    }

    #[test]
    fn chords_read_skarn_and_xdg_spellings() {
        let chord = |text: &str| parse_chord(text).unwrap();
        let super_shift_p = Chord {
            logo: true,
            ctrl: false,
            alt: false,
            shift: true,
            keysym: Keysym::p,
        };
        // Skarn's spelling, the XDG shortcuts specification's, and anything in between.
        let spellings = [
            "Super+Shift+P",
            "LOGO+SHIFT+p",
            "shift+logo+P",
            "Mod4+Shift+p",
            " Win + shift + p ",
        ];
        for text in spellings {
            assert_eq!(chord(text), super_shift_p, "{text:?}");
        }
        let ctrl_alt_r = Chord {
            logo: false,
            ctrl: true,
            alt: true,
            shift: false,
            keysym: Keysym::r,
        };
        for text in ["CTRL+ALT+r", "Ctrl+Alt+R", "CONTROL+META+r", "Mod1+Control+r"] {
            assert_eq!(chord(text), ctrl_alt_r, "{text:?}");
        }
        // A [binds] entry's chord is the same chord.
        let bind = parse_keybind("Super+Shift+P", exit()).unwrap();
        assert_eq!(bind.chord(), super_shift_p);
        // Keys by xkb name in any case: XF86 keys, the keypad, `+` itself.
        assert_eq!(chord("xf86audiomute").keysym, Keysym::XF86_AudioMute);
        assert_eq!(chord("CTRL+kp_add").keysym, Keysym::KP_Add);
        assert_eq!(chord("Ctrl+KP_1").keysym, Keysym::KP_1);
        assert_eq!(chord("LOGO+plus"), chord("Super++"));
    }

    #[test]
    fn locks_and_nul_bytes_are_not_chords() {
        for text in ["NUM+KP_1", "CTRL+NUM+KP_1", "Ctrl+Num+Return", "Caps+a", "LOGO+CAPS+e"] {
            let err = parse_chord(text).unwrap_err();
            assert!(err.contains("is a lock"), "{text:?}: {err}");
        }
        // xkbcommon would panic on the NUL; it is an unknown key instead, in the config too.
        assert!(parse_chord("Super+\0").is_err());
        assert!(parse_chord("Super+e\0").is_err());
        let config = table_only("\"Super+\\u0000\" = \"close-window\"\n\"Super+Q\" = \"exit\"\n");
        assert_eq!(compile_binds(&config).len(), 1);
    }

    #[test]
    fn chords_are_spelled_canonically_and_described_for_people() {
        let chord = |text: &str| parse_chord(text).unwrap();
        let spelled = |text: &str| (chord(text).canonical(), chord(text).describe());
        let pair = |canonical: &str, described: &str| (canonical.to_string(), described.to_string());
        assert_eq!(spelled("LOGO+SHIFT+p"), pair("Super+Shift+p", "Super+Shift+P"));
        assert_eq!(spelled("ctrl+alt+R"), pair("Ctrl+Alt+r", "Ctrl+Alt+R"));
        // Modifiers in the order Super, Ctrl, Alt, Shift, whatever the order written.
        assert_eq!(
            spelled("Shift+Alt+Ctrl+Super+Return"),
            pair("Super+Ctrl+Alt+Shift+Return", "Super+Ctrl+Alt+Shift+Return")
        );
        assert_eq!(spelled("xf86audiomute"), pair("XF86AudioMute", "XF86AudioMute"));
        assert_eq!(spelled("print"), pair("Print", "Print"));
        assert_eq!(spelled("Super++"), pair("Super+plus", "Super+plus"));
        assert_eq!(spelled("Ctrl+kp_add"), pair("Ctrl+KP_Add", "Ctrl+KP_Add"));
        assert_eq!(spelled("Alt+1"), pair("Alt+1", "Alt+1"));
        assert_eq!(spelled("Alt+Cyrillic_A"), pair("Alt+Cyrillic_a", "Alt+Cyrillic_a"));
        // Two names of one keysym are one chord.
        assert_eq!(spelled("Ctrl+L1"), pair("Ctrl+F11", "Ctrl+F11"));

        // Both forms parse back to the chord they came from.
        for text in [
            "LOGO+SHIFT+p",
            "Shift+Alt+Ctrl+Super+Return",
            "XF86AudioMute",
            "Super++",
            "Alt+1",
        ] {
            assert_eq!(chord(&chord(text).canonical()), chord(text), "{text:?}");
            assert_eq!(chord(&chord(text).describe()), chord(text), "{text:?}");
        }
    }

    #[test]
    fn keypad_keys_match_by_their_base_keysym_or_with_num_lock() {
        let ctrl = mods(false, false, true, false);
        let num_lock = ModifiersState { num_lock: true, ..ctrl };
        // The keypad's 1 is KP_End without modifiers and KP_1 with Num Lock on.
        let digit = parse_chord("Ctrl+KP_1").unwrap();
        assert!(digit.matches(&num_lock, Some(Keysym::KP_End), Keysym::KP_1));
        assert!(!digit.matches(&ctrl, Some(Keysym::KP_End), Keysym::KP_End));
        let end = parse_chord("Ctrl+KP_End").unwrap();
        assert!(end.matches(&num_lock, Some(Keysym::KP_End), Keysym::KP_1));
        assert!(end.matches(&ctrl, Some(Keysym::KP_End), Keysym::KP_End));
        // Num Lock is no modifier: without Ctrl, nothing.
        let bare = ModifiersState {
            num_lock: true,
            ..ModifiersState::default()
        };
        assert!(!end.matches(&bare, Some(Keysym::KP_End), Keysym::KP_1));
    }

    #[test]
    fn safe_chords_hold_super_ctrl_or_alt_or_a_key_that_types_nothing() {
        let safe = |text: &str| parse_chord(text).unwrap().is_safe();
        for text in [
            "Super+a",
            "Ctrl+a",
            "Alt+a",
            "LOGO+SHIFT+p",
            "Ctrl+Shift+Return",
            "Alt+space",
        ] {
            assert!(safe(text), "{text:?}");
        }
        // No modifier needed: F1–F24, XF86 keys, and Print, Pause and Scroll Lock.
        let bare = [
            "F1",
            "F12",
            "F24",
            "Shift+F13",
            "XF86AudioMute",
            "XF86AudioRaiseVolume",
            "XF86Calculator",
            "Print",
            "Pause",
            "Scroll_Lock",
            "Shift+Print",
        ];
        for text in bare {
            assert!(safe(text), "{text:?}");
        }
        // Keys that type, bare or with Shift alone: Shift+letter is typing.
        let typing = [
            "a",
            "Shift+a",
            "SHIFT+z",
            "1",
            "Shift+1",
            "space",
            "Return",
            "Escape",
            "Tab",
            "BackSpace",
            "KP_1",
            "Shift+KP_Enter",
            "Cyrillic_a",
            "F25",
            "Sys_Req",
        ];
        for text in typing {
            assert!(!safe(text), "{text:?}");
        }
        // A modifier or lock key as the key, whatever the modifiers: a grab would swallow every
        // press of that modifier. xkeysym's list covers the ISO level and group keys as well.
        let modifiers = [
            "Ctrl+Control_L",
            "Ctrl+Control_R",
            "Alt+Alt_L",
            "Alt+Alt_R",
            "Super+Super_L",
            "Super+Super_R",
            "Alt+Shift+Shift_L",
            "Ctrl+Shift_R",
            "Ctrl+Meta_L",
            "Super+Hyper_R",
            "Ctrl+Caps_Lock",
            "Ctrl+Shift_Lock",
            "Ctrl+Num_Lock",
            "Ctrl+Mode_switch",
            "Ctrl+ISO_Level3_Shift",
            "Ctrl+ISO_Level5_Lock",
            "Ctrl+ISO_Lock",
            "Alt+ISO_Next_Group",
            "Alt+ISO_Last_Group_Lock",
            "Super+Ctrl+Alt+Shift+Control_L",
        ];
        for text in modifiers {
            assert!(!safe(text), "{text:?}");
        }
    }

    #[test]
    fn virtual_terminal_switches() {
        let vt = |text: &str| parse_chord(text).unwrap().vt_switch();
        assert_eq!(vt("Ctrl+Alt+F1"), Some(1));
        assert_eq!(vt("CTRL+ALT+F12"), Some(12));
        // xkb's key type ignores Super, but not Shift: Ctrl+Alt+Shift+F2 is F2.
        assert_eq!(vt("Super+Ctrl+Alt+F2"), Some(2));
        assert_eq!(vt("Ctrl+Alt+Shift+F2"), None);
        for text in ["Ctrl+Alt+F13", "Ctrl+F1", "Alt+F1", "F1", "Super+F3"] {
            assert_eq!(vt(text), None, "{text:?}");
        }
        // The switch keysyms themselves, with any modifiers.
        assert_eq!(vt("XF86Switch_VT_5"), Some(5));
        assert_eq!(vt("Alt+XF86Switch_VT_12"), Some(12));
        assert!(parse_chord("Ctrl+Alt+F3").unwrap().is_vt_switch());
        assert!(!parse_chord("Super+F3").unwrap().is_vt_switch());
    }

    #[test]
    fn keysym_lowering() {
        assert_eq!(keysym_to_lower(Keysym::E), Keysym::e);
        assert_eq!(keysym_to_lower(Keysym::e), Keysym::e);
        assert_eq!(keysym_to_lower(Keysym::Cyrillic_U), Keysym::Cyrillic_u);
        assert_eq!(keysym_to_lower(Keysym::Return), Keysym::Return);
        assert_eq!(keysym_to_lower(Keysym::F2), Keysym::F2);
        assert_eq!(keysym_to_lower(Keysym::_1), Keysym::_1);
    }

    #[test]
    fn parses_example_config_shapes() {
        let config = parse(
            r##"
[general]
cursor_theme = "Adwaita"
cursor_size = 32
repeat_delay = 300
repeat_rate = 40
startup = ["kitty", "waybar"]

[outputs."DP-1"]
hdr = "auto"
sdr_white = 203
mode = "3840x2160@144"
position = [0, 0]
scale = 1.5
vrr = "auto"

[binds]
"Super+Shift+E" = "exit"
"Super+Return" = { spawn = "kitty" }
"Super+T" = { spawn = ["kitty", "--single-instance"] }
"Super+Q" = "close-window"
"Super+H" = { toggle-hdr = "*" }
"Super+Shift+R" = "reload-config"
"Super+F3" = { vt = 3 }
"Super+M" = "toggle-maximize"
"Super+Tab" = "cycle-window"

[decorations]
titlebar_height = 28
border_width = 0
resize_handle_width = 10
active_background = "#123456"
button_hover = "#ffffff40"
"##,
        )
        .unwrap();
        assert_eq!(config.binds["Super+M"], BindValue::action(Action::ToggleMaximize {}));
        assert_eq!(config.binds["Super+Tab"], BindValue::action(Action::CycleWindow {}));
        assert_eq!(config.decorations.titlebar_height, 28);
        assert_eq!(config.decorations.active_background, crate::decor::Rgba::rgb(0x12, 0x34, 0x56));
        assert_eq!(config.decorations.button_hover, crate::decor::Rgba::rgba(255, 255, 255, 0x40));
        assert_eq!(config.decorations.border_width, 0);
        assert_eq!(config.decorations.resize_handle_width, 10);
        assert_eq!(parse("").unwrap().decorations.resize_handle_width, 8);
        assert_eq!(config.general.cursor_theme.as_deref(), Some("Adwaita"));
        assert_eq!(config.general.cursor_size, Some(32));
        assert_eq!(config.general.repeat_delay, 300);
        assert_eq!(config.general.startup.len(), 2);
        assert!(config.general.xwayland, "xwayland is on unless the config turns it off");
        assert!(!parse("[general]\nxwayland = false\n").unwrap().general.xwayland);
        let output = &config.outputs["DP-1"];
        assert_eq!(output.hdr, ColorMode::Auto);
        assert_eq!(output.sdr_white, 203.0);
        assert_eq!(output.mode.as_deref(), Some("3840x2160@144"));
        assert_eq!(output.position, Some([0, 0]));
        assert_eq!(output.scale, Some(1.5));
        assert_eq!(output.vrr, crate::backend::vrr::VrrMode::Auto);
        assert_eq!(parse("[outputs.\"*\"]\nscale = 2\n").unwrap().outputs["*"].scale, Some(2.0));
        assert_eq!(config.binds["Super+Shift+E"], BindValue::action(Action::Exit {}));
        assert_eq!(config.binds["Super+Return"], BindValue::action(Action::spawn(Command::Shell("kitty".into()))));
        assert_eq!(
            config.binds["Super+T"],
            BindValue::action(Action::spawn(Command::Argv(vec!["kitty".into(), "--single-instance".into()])))
        );
        assert_eq!(config.binds["Super+Q"], BindValue::action(Action::CloseWindow { id: None }));
        assert_eq!(config.binds["Super+H"], BindValue::action(Action::toggle_hdr(OutputRef::All)));
        assert_eq!(config.binds["Super+Shift+R"], BindValue::action(Action::ReloadConfig {}));
        assert_eq!(config.binds["Super+F3"], BindValue::action(Action::vt(3)));

        // Super+Shift+E replaces its default; the other eight are added, after the panel's layer.
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), default_binds().len() + panel_default_binds().len() + 8);
        assert!(parse("[decorations]\nactive_background = \"red\"\n").is_err());
        assert!(parse("[decorations]\nnope = 1\n").is_err());
    }

    #[test]
    fn an_empty_decorations_key_keeps_its_default() {
        let config = parse(
            "[decorations]\nborder_width = 0\nactive_background = \"\"\nclose_hover = \"\"\n\
             font = \"\"\n",
        )
        .unwrap();
        let defaults = crate::decor::DecorationsConfig::default();
        assert_eq!(config.decorations.active_background, defaults.active_background);
        assert_eq!(config.decorations.close_hover, defaults.close_hover);
        assert_eq!(config.decorations.font, "");
        assert_eq!(config.decorations.border_width, 0);
        // Only an empty string: blanks are still no colour, and errors after a removed key
        // still point at the right line.
        assert!(parse("[decorations]\nactive_background = \" \"\n").is_err());
        let err = parse("[decorations]\nactive_text = \"\"\ntitlebar_height = \"tall\"\n")
            .unwrap_err();
        assert!(err.starts_with("line 3, column "), "{err}");
    }

    #[test]
    fn empty_config_is_default_and_errors_carry_positions() {
        assert_eq!(parse("").unwrap(), Config::default());
        let defaults: Vec<Keybind> = default_binds().into_iter().chain(panel_default_binds()).collect();
        assert_eq!(compile_binds(&Config::default()), defaults);
        assert_eq!(compile_binds(&Config::without_panel()), default_binds());
        let err = parse("[general]\nrepeat_delay = \"fast\"\n").unwrap_err();
        assert!(err.starts_with("line 2, column "), "{err}");
        let err = parse("[general]\nnope = 1\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn missing_file_is_default() {
        let path = std::env::temp_dir().join("skarn-test-config-that-does-not-exist/config.toml");
        assert_eq!(load(&path).unwrap(), Config::default());
    }

    #[test]
    fn unknown_keys_in_inline_actions_are_errors() {
        assert!(parse("[binds]\n\"Super+Return\" = { spawn = \"kitty\", bogus = 1 }\n").is_err());
        assert!(parse("[binds]\n\"Super+F2\" = { vt = 2, spawn = \"kitty\" }\n").is_err());
        assert!(parse("[binds]\n\"Super+H\" = { toggle-hdr = \"*\", vt = 1 }\n").is_err());
        assert!(parse("[binds]\n\"Super+H\" = { nope = 1 }\n").is_err());
        assert!(parse("[binds]\n\"Super+H\" = \"no-such-action\"\n").is_err());
        // The well-formed shapes still parse.
        let config = parse("[binds]\n\"Super+Return\" = { spawn = \"kitty\" }\n\"Super+F2\" = { vt = 2 }\n").unwrap();
        assert_eq!(config.binds["Super+F2"], BindValue::action(Action::vt(2)));
    }

    #[test]
    fn stop_sharing_is_a_bindable_action() {
        let stop = Action::StopSharing {};
        let config = parse("[binds]\n\"Super+Shift+Escape\" = \"stop-sharing\"\n").unwrap();
        assert_eq!(config.binds["Super+Shift+Escape"], BindValue::action(stop.clone()));
        let binds = compile_binds(&config);
        let bind = binds.iter().find(|bind| bind.action == stop).unwrap();
        assert_eq!(bind.keysym, Keysym::Escape);
        assert!(bind.logo && bind.shift && !bind.ctrl && !bind.alt);
        let underscore = parse("[binds]\n\"Super+X\" = \"stop_sharing\"\n");
        assert!(underscore.is_err(), "spelt with a hyphen");
        // The example config suggests it.
        assert!(include_str!("../../config.example.toml").contains("# \"Super+Shift+Escape\" = \"stop-sharing\"\n"));
    }

    /// How many binds the defaults make with the panel on (as it is by default).
    fn every_default() -> usize {
        default_binds().len() + panel_default_binds().len()
    }

    /// A config with only `[binds]`, without Skarn's defaults.
    fn table_only(binds: &str) -> Config {
        parse(&format!("[general]\ndefault_binds = false\n\n[binds]\n{binds}")).unwrap()
    }

    /// The bind of `chord` in `binds`, found by its canonical form.
    fn bound<'a>(binds: &'a [Keybind], chord: &str) -> Option<&'a Keybind> {
        let chord = parse_chord(chord).unwrap();
        binds.iter().find(|bind| bind.chord() == chord)
    }

    #[test]
    fn binds_without_exit_get_the_default_exit_bind() {
        let exit = parse_keybind("Super+Shift+E", Action::EXIT).unwrap();
        let config = table_only("\"Super+Return\" = { spawn = \"kitty\" }\n");
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), 2);
        assert_eq!(binds[0].action, Action::spawn(Command::Shell("kitty".into())));
        assert_eq!(binds[0].origin, BindOrigin::Config);
        assert_eq!(binds[1].chord(), exit.chord());
        assert_eq!(binds[1].action, Action::EXIT);
        assert_eq!(binds[1].origin, BindOrigin::Default);
        // An exit bind that fails to parse does not count.
        let config = table_only("\"Super+Return\" = { spawn = \"kitty\" }\n\"Hyper+Q\" = \"exit\"\n");
        assert_eq!(compile_binds(&config).len(), 2);
        // A surviving exit bind is left alone.
        let config = table_only("\"Super+Q\" = \"exit\"\n");
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].keysym, Keysym::q);
        // No table and no defaults: the safety net alone.
        let config = parse("[general]\ndefault_binds = false\n").unwrap();
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].action, Action::EXIT);
    }

    #[test]
    fn removing_every_exit_puts_super_shift_e_back() {
        // Unbinding the default exit chord brings it straight back.
        let binds = compile_binds(&parse("[binds]\n\"Super+Shift+E\" = \"none\"\n").unwrap());
        let exit = bound(&binds, "Super+Shift+E").unwrap();
        assert_eq!(exit.action, Action::EXIT);
        assert_eq!(exit.origin, BindOrigin::Default);
        assert_eq!(binds.len(), every_default());
        // Rebinding the exit chord to something else: the exit bind replaces it, as the chord
        // cannot hold two binds.
        let binds = compile_binds(&parse("[binds]\n\"Super+Shift+E\" = \"toggle-maximize\"\n").unwrap());
        let exits: Vec<_> = binds.iter().filter(|bind| bind.action == Action::EXIT).collect();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].chord(), parse_chord("Super+Shift+E").unwrap());
        assert_eq!(binds.iter().filter(|bind| bind.chord() == exits[0].chord()).count(), 1);
        // Exit moved to another chord: nothing is put back, and the old chord is free.
        let binds =
            compile_binds(&parse("[binds]\n\"Super+Shift+E\" = \"none\"\n\"Ctrl+Alt+Delete\" = \"exit\"\n").unwrap());
        assert!(bound(&binds, "Super+Shift+E").is_none());
        assert_eq!(bound(&binds, "Ctrl+Alt+Delete").unwrap().action, Action::EXIT);
    }

    #[test]
    fn bind_errors_name_the_line_and_column_of_the_value() {
        // A typo next to the action, as before the action type moved to skarn-ipc.
        let err = parse("[binds]\n\"Super+Return\" = { spawn = \"kitty\", bogus = 1 }\n").unwrap_err();
        assert!(err.starts_with("line 2, column 18:"), "{err}");
        // Synthetic input is IPC only (contract A1), in every written form.
        let err = parse("[general]\n\n[binds]\n\"Super+A\" = { key = \"a\" }\n").unwrap_err();
        assert!(
            err.starts_with("line 4, column 13:") && err.contains("IPC-only"),
            "{err}"
        );
        let err = parse("[binds]\n\"Super+Q\" = \"exit\"\n\"Super+R\" = \"release-input\"\n").unwrap_err();
        assert!(err.starts_with("line 3, column "), "{err}");
        let err = parse("[binds]\n\"Super+T\" = { type = { text = \"hi\" } }\n").unwrap_err();
        assert!(err.starts_with("line 2, column "), "{err}");
        // So is a bad bind flag, and 01's wrapper form.
        let err = parse("[binds]\n\"Super+Q\" = { exit = {}, repeat = \"yes\" }\n").unwrap_err();
        assert!(err.starts_with("line 2, column "), "{err}");
        assert!(parse("[binds]\n\"Super+Q\" = { action = \"exit\", locked = true }\n").is_err());
    }

    #[test]
    fn bind_flags_compile_into_the_keybind() {
        let config = parse(
            "[binds]\n\
             \"XF86AudioRaiseVolume\" = { spawn = \"wpctl\", repeat = true, when-locked = true }\n\
             \"Super+Shift+E\" = { exit = {}, when-locked = true, when-inhibited = true }\n\
             \"Super+Q\" = \"close-window\"\n",
        )
        .unwrap();
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), every_default() + 1, "two defaults replaced, one added");
        let find = |keysym: Keysym| binds.iter().find(|bind| bind.keysym == keysym).unwrap();
        let volume = find(Keysym::XF86_AudioRaiseVolume);
        assert!(volume.repeat && volume.locked && !volume.inhibited);
        assert_eq!(volume.action.name(), "spawn");
        let exit = find(Keysym::e);
        assert!(!exit.repeat && exit.locked && exit.inhibited);
        assert_eq!(exit.action, Action::EXIT);
        let close = find(Keysym::q);
        assert!(!close.repeat && !close.locked && !close.inhibited);
        // Built-in and flagless binds have every flag off.
        for bind in default_binds() {
            assert!(!bind.repeat && !bind.locked && !bind.inhibited, "{:?}", bind.chord());
        }
    }

    #[test]
    fn none_and_pointer_chords_bind_no_key() {
        let config = table_only(
            "\"Super+Q\" = \"none\"\n\"Super+MouseLeft\" = \"move-window-interactive\"\n\"Super+E\" = \"exit\"\n",
        );
        assert_eq!(config.binds["Super+Q"], BindValue::Unbind);
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), 1);
        assert_eq!(binds[0].action, Action::EXIT);
        // A pointer-only action on a key chord is a config error (contract A34); one a config
        // built in code holds does not replace the default of its chord either: it is skipped
        // whole.
        assert!(parse("[binds]\n\"Super+M\" = \"move-window-interactive\"\n").is_err());
        let mut config = Config::default();
        config
            .binds
            .insert("Print".into(), BindValue::action(Action::MoveWindowInteractive {}));
        let binds = compile_binds(&config);
        assert_eq!(bound(&binds, "Print").unwrap().action.name(), "screenshot");
        // The new spellings of the catalogue parse too.
        let config = table_only("\"Super+1\" = { focus-workspace = 1 }\n\"Super+E\" = \"exit\"\n");
        assert_eq!(compile_binds(&config).len(), 2);
    }

    #[test]
    fn the_default_binds_are_the_examples() {
        let example = parse(include_str!("../../config.example.toml")).unwrap();
        assert!(example.general.default_binds, "the example shows the default");
        // The example's table alone is the default set: same chords, actions and flags. Without
        // the panel, whose layer the example lists in its comments.
        let without_panel = |config: Config| Config {
            general: GeneralConfig {
                panel: false,
                ..config.general
            },
            ..config
        };
        let merged_example = without_panel(example.clone());
        let example = Config {
            general: GeneralConfig {
                default_binds: false,
                panel: false,
                ..GeneralConfig::default()
            },
            ..example
        };
        let spell = |binds: Vec<Keybind>| -> Vec<(String, Action, bool, bool, bool)> {
            let mut spelt: Vec<_> = binds
                .into_iter()
                .map(|bind| {
                    (
                        bind.chord().canonical(),
                        bind.action,
                        bind.locked,
                        bind.inhibited,
                        bind.repeat,
                    )
                })
                .collect();
            spelt.sort_by(|a, b| a.0.cmp(&b.0));
            spelt
        };
        let defaults = default_binds();
        assert!(defaults.iter().all(|bind| bind.origin == BindOrigin::Default));
        assert_eq!(spell(compile_binds(&example)), spell(defaults.clone()));
        // Every chord is bound once.
        let chords: BTreeSet<String> = defaults.iter().map(|bind| bind.chord().canonical()).collect();
        assert_eq!(chords.len(), defaults.len());
        // The example's table over the defaults changes nothing but the origin.
        let merged = compile_binds(&merged_example);
        assert_eq!(spell(merged.clone()), spell(defaults.clone()));
        assert!(merged.iter().all(|bind| bind.origin == BindOrigin::Config));
        // No config at all is exactly the defaults.
        assert_eq!(compile_binds(&Config::without_panel()), defaults);

        // The pointer binds too (contract A34): the example lists Skarn's two.
        let pointer = |binds: Vec<crate::pointer_binds::PointerBind>| -> Vec<(String, &'static str)> {
            let mut spelt: Vec<_> = binds
                .into_iter()
                .map(|bind| (bind.chord.describe(), bind.action.name()))
                .collect();
            spelt.sort();
            spelt
        };
        let pointer_defaults = crate::pointer_binds::compile_pointer_binds(&Config::default());
        let expected = vec![
            ("Super+MouseLeft".to_owned(), "move-window-interactive"),
            ("Super+MouseRight".to_owned(), "resize-window-interactive"),
        ];
        assert_eq!(pointer(pointer_defaults.clone()), expected);
        assert!(pointer_defaults.iter().all(|bind| bind.origin == BindOrigin::Default));
        assert_eq!(
            pointer(crate::pointer_binds::compile_pointer_binds(&example)),
            expected,
            "the example's table alone"
        );
        let merged = crate::pointer_binds::compile_pointer_binds(&merged_example);
        assert_eq!(pointer(merged.clone()), expected);
        assert!(merged.iter().all(|bind| bind.origin == BindOrigin::Config));
    }

    #[test]
    fn the_default_set_is_small() {
        let binds = default_binds();
        let action = |chord: &str| {
            bound(&binds, chord)
                .unwrap_or_else(|| panic!("{chord} is bound"))
                .action
                .clone()
        };
        assert_eq!(action("Super+Shift+E"), Action::EXIT);
        for n in 1..=9 {
            let focus = action(&format!("Super+{n}"));
            assert_eq!(
                focus.to_value(),
                serde_json::json!({ "focus-workspace": { "workspace": n } })
            );
            let moved = action(&format!("Super+Shift+{n}"));
            assert_eq!(moved.name(), "move-window-to-workspace");
            assert_eq!(
                moved.to_value()["move-window-to-workspace"]["workspace"],
                serde_json::json!(n)
            );
        }
        assert!(bound(&binds, "Super+0").is_none(), "the user's to add");
        assert_eq!(action("Print").name(), "screenshot");
        assert_eq!(action("Alt+F4"), Action::CloseWindow { id: None });
        assert_eq!(action("Super+F11"), Action::ToggleFullscreen {});
        assert_eq!(action("Super+Escape").name(), "toggle-shortcuts-inhibit");
        assert_eq!(action("Super+Left").name(), "snap-window");
        assert_eq!(
            binds.len(),
            27,
            "exit, close, fullscreen, four snaps, nine workspaces, nine moves, the screenshot and the \
             inhibitor's way out"
        );
        // No default needs a program of its own, nor is a pointer or IPC-only action.
        assert!(binds.iter().all(|bind| bind.action.name() != "spawn"));
        assert!(binds
            .iter()
            .all(|bind| bind.action.bindable() && !bind.action.pointer_only()));
    }

    #[test]
    fn an_entry_replaces_the_default_of_its_canonical_chord() {
        let config = parse("[binds]\n\"super+shift+e\" = \"reload-config\"\n\"Super+Shift+X\" = \"exit\"\n").unwrap();
        let binds = compile_binds(&config);
        let replaced = bound(&binds, "Super+Shift+E").unwrap();
        assert_eq!(replaced.action, Action::ReloadConfig {});
        assert_eq!(replaced.origin, BindOrigin::Config);
        assert_eq!(binds.iter().filter(|bind| bind.chord() == replaced.chord()).count(), 1);
        // Replaced in place, the new chord added after the defaults.
        assert_eq!(binds.len(), every_default() + 1);
        assert_eq!(binds.last().unwrap().chord(), parse_chord("Super+Shift+X").unwrap());
        // Every other default is untouched.
        let others = binds.iter().filter(|bind| bind.origin == BindOrigin::Default).count();
        assert_eq!(others, every_default() - 1);
    }

    #[test]
    fn none_removes_a_default() {
        let config = parse("[binds]\n\"print\" = \"none\"\n\"Super+F12\" = \"none\"\n").unwrap();
        let binds = compile_binds(&config);
        assert!(bound(&binds, "Print").is_none());
        assert_eq!(
            binds.len(),
            every_default() - 1,
            "an unbound chord that had no bind is fine"
        );
        assert!(bound(&binds, "Super+1").is_some(), "the other defaults stay");
    }

    #[test]
    fn default_binds_false_leaves_only_the_table() {
        let config = table_only("\"Super+Q\" = \"close-window\"\n\"Super+Shift+E\" = \"exit\"\n");
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), 2);
        assert!(binds.iter().all(|bind| bind.origin == BindOrigin::Config));
        assert!(bound(&binds, "Super+1").is_none());
        // Unset, it is true.
        assert!(parse("").unwrap().general.default_binds);
    }

    /// A5's table (L2): chord, action, `repeat`, `when-locked`.
    fn panel_layer() -> Vec<(&'static str, Action, bool, bool)> {
        use skarn_ipc::action::{AudioTarget, MediaCommand, PanelPopupName, VolumeChange};
        let brightness = |change| Action::Brightness { change };
        let toggle = |popup| Action::PanelToggle {
            popup,
            output: OutputRef::Focused,
        };
        let volume = |change| Action::Volume {
            change,
            target: AudioTarget::Output,
        };
        let media = |command| Action::Media { command };
        vec![
            ("Super_L", toggle(PanelPopupName::Launcher), false, false),
            ("Super+W", toggle(PanelPopupName::Wallpaper), false, false),
            ("Super+C", toggle(PanelPopupName::Clipboard), false, false),
            ("Super+L", Action::Lock {}, false, false),
            ("XF86AudioRaiseVolume", volume(VolumeChange::Raise(5)), true, true),
            ("XF86AudioLowerVolume", volume(VolumeChange::Lower(5)), true, true),
            (
                "XF86AudioMute",
                Action::ToggleMute {
                    target: AudioTarget::Output,
                },
                false,
                true,
            ),
            (
                "XF86AudioMicMute",
                Action::ToggleMute {
                    target: AudioTarget::Input,
                },
                false,
                true,
            ),
            ("XF86AudioPlay", media(MediaCommand::PlayPause), false, true),
            ("XF86AudioPause", media(MediaCommand::PlayPause), false, true),
            ("XF86AudioStop", media(MediaCommand::Stop), false, true),
            ("XF86AudioNext", media(MediaCommand::Next), false, true),
            ("XF86AudioPrev", media(MediaCommand::Previous), false, true),
            ("XF86MonBrightnessUp", brightness(VolumeChange::Raise(5)), true, true),
            ("XF86MonBrightnessDown", brightness(VolumeChange::Lower(5)), true, true),
        ]
    }

    #[test]
    fn the_panel_adds_exactly_its_default_layer() {
        let on = parse("[general]\npanel = true\n").unwrap();
        let binds = compile_binds(&on);
        let layer = panel_layer();
        assert_eq!(binds.len(), default_binds().len() + layer.len());
        assert_eq!(panel_default_binds().len(), layer.len());
        for (chord, action, repeat, locked) in &layer {
            let bind = bound(&binds, chord).unwrap_or_else(|| panic!("{chord} is bound"));
            assert_eq!(bind.action, *action, "{chord}");
            assert_eq!((bind.repeat, bind.locked, bind.inhibited), (*repeat, *locked, false), "{chord}");
            assert_eq!(bind.origin, BindOrigin::Default, "{chord}");
            assert!(bind.action.bindable() && !bind.action.pointer_only(), "{chord}");
            // None is one of S1's defaults, which the layer leaves as they are.
            assert!(bound(&default_binds(), chord).is_none(), "{chord} is not an S1 default");
        }
        for bind in default_binds() {
            assert_eq!(bound(&binds, &bind.chord().describe()), Some(&bind));
        }
        // The panel off: S1's set, unchanged. On is the default.
        assert_eq!(compile_binds(&parse("[general]\npanel = false\n").unwrap()), default_binds());
        assert_eq!(compile_binds(&Config::default()), binds);
        // No default layers at all: neither set.
        let bare = parse("[general]\npanel = true\ndefault_binds = false\n").unwrap();
        let binds = compile_binds(&bare);
        assert_eq!(binds.len(), 1, "only the exit bind put back");
        assert!(bound(&binds, "Super_L").is_none());
    }

    #[test]
    fn binds_override_the_panel_layer_chord_by_chord() {
        let config = parse(
            "[general]\npanel = true\n\n[binds]\n\"Super+W\" = { spawn = \"rofi -show drun\" }\n\
             \"super+c\" = \"none\"\n\"XF86AudioMute\" = { spawn = \"wpctl\" }\n",
        )
        .unwrap();
        let binds = compile_binds(&config);
        assert_eq!(binds.len(), default_binds().len() + panel_layer().len() - 1);
        let w = bound(&binds, "Super+W").unwrap();
        assert_eq!(w.action, Action::spawn(Command::Shell("rofi -show drun".into())));
        assert_eq!(w.origin, BindOrigin::Config);
        assert!(bound(&binds, "Super+C").is_none(), "\"none\" removes a panel default");
        // The entry's own flags: none.
        let mute = bound(&binds, "XF86AudioMute").unwrap();
        assert!(!mute.locked && mute.origin == BindOrigin::Config);
        // The rest of the layer stays.
        assert_eq!(bound(&binds, "Super_L").unwrap().origin, BindOrigin::Default);
        assert!(bound(&binds, "XF86AudioRaiseVolume").unwrap().repeat);
    }

    #[test]
    fn super_shift_2_matches_on_a_swedish_keyboard() {
        // Shift+2 types `"` on a Swedish layout, so the pressed key's modified keysym is
        // `quotedbl`; the layout-independent keysym is still `2`.
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&context, "evdev", "pc105", "se", "", None, 0)
            .expect("xkeyboard-config compiles the se layout");
        let mut state = xkb::State::new(&keymap);
        const KEY_2: u32 = 11;
        const KEY_SHIFT_L: u32 = 50;
        state.update_key(xkb::Keycode::new(KEY_SHIFT_L), xkb::KeyDirection::Down);
        let modified = state.key_get_one_sym(xkb::Keycode::new(KEY_2));
        assert_eq!(modified, Keysym::quotedbl);
        let raw = keymap.key_get_syms_by_level(xkb::Keycode::new(KEY_2), 0, 0)[0];
        assert_eq!(raw, Keysym::_2);
        let mods = ModifiersState {
            logo: true,
            shift: true,
            ..ModifiersState::default()
        };
        let binds = default_binds();
        let fired = binds
            .iter()
            .find(|bind| bind.matches(&mods, Some(raw), modified))
            .unwrap();
        assert_eq!(fired.chord(), parse_chord("Super+Shift+2").unwrap());
        assert_eq!(fired.action.name(), "move-window-to-workspace");
        // Without Shift it is Super+2.
        let mods = ModifiersState {
            logo: true,
            ..ModifiersState::default()
        };
        let fired = binds.iter().find(|bind| bind.matches(&mods, Some(raw), raw)).unwrap();
        assert_eq!(fired.chord(), parse_chord("Super+2").unwrap());
    }

    #[test]
    fn spawning_a_missing_program_is_an_error_not_a_panic() {
        let command = Command::Argv(vec!["/nonexistent/skarn-no-such-program".into(), "--flag".into()]);
        let err = spawn_command(&command, [("XCURSOR_THEME", "Adwaita")]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(spawn_command(&Command::Argv(Vec::new()), []).is_err());
    }

    #[test]
    fn a_spawn_runs_in_its_working_directory_with_its_env() {
        let dir = std::env::temp_dir().join(format!("skarn-spawn-cwd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let command = Command::Shell("printf '%s %s' \"$(pwd -P)\" \"$SKARN_TEST_VALUE\" > out".into());
        let mut child = spawn_command_in(&command, [("SKARN_TEST_VALUE", "set")], Some(&dir)).unwrap();
        assert!(child.wait().unwrap().success());
        let out = std::fs::read_to_string(dir.join("out")).unwrap();
        assert_eq!(out, format!("{} set", dir.canonicalize().unwrap().display()));
        std::fs::remove_dir_all(&dir).unwrap();

        // A working directory that does not exist fails the spawn instead of running elsewhere.
        let missing = Path::new("/nonexistent/skarn-no-such-directory");
        assert!(spawn_command_in(&Command::Argv(vec!["/bin/true".into()]), [], Some(missing)).is_err());
    }

    /// The programs Skarn started end with it: asked first, and killed when they do not listen.
    #[test]
    fn started_programs_end_with_skarn() {
        let polite = Command::Argv(vec!["/bin/sh".into(), "-c".into(), "sleep 30".into()]);
        // One that leaves a child of its own behind, and one that will not be told.
        let family = Command::Argv(vec!["/bin/sh".into(), "-c".into(), "sleep 31 & wait".into()]);
        let deaf = Command::Argv(vec!["/bin/sh".into(), "-c".into(), "trap '' TERM; sleep 32 & wait".into()]);
        let mut children: Vec<Child> = [&polite, &family, &deaf]
            .into_iter()
            .map(|command| spawn_command(command, []).unwrap())
            .collect();
        let groups: Vec<u32> = children.iter().map(Child::id).collect();
        // Until each shell runs its script (the trap is set).
        std::thread::sleep(std::time::Duration::from_millis(300));
        let started = std::time::Instant::now();
        assert_eq!(ask_children_to_end(&mut children), 3);
        let killed = end_children_by(&mut children, started + std::time::Duration::from_millis(600));
        assert!(children.is_empty());
        assert_eq!(killed, 1, "only the one that ignores the request is killed");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // Nothing of any of the three groups is left, their own children included.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let left = |group: u32| {
            let pid = rustix::process::Pid::from_raw(group as i32).unwrap();
            rustix::process::test_kill_process_group(pid).is_ok()
        };
        while groups.iter().any(|group| left(*group)) {
            assert!(std::time::Instant::now() < deadline, "a started program outlived Skarn");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // And none where nothing runs.
        assert_eq!(ask_children_to_end(&mut Vec::new()), 0);
        assert_eq!(end_children_by(&mut Vec::new(), std::time::Instant::now()), 0);
    }

    /// A program Skarn starts has nothing of Skarn's open. Skarn's own descriptors are
    /// close-on-exec; one a library left inheritable (the NVIDIA driver keeps such a pipe) went
    /// to every program started from the panel.
    #[test]
    fn a_started_program_inherits_no_stray_descriptor() {
        use std::os::fd::AsRawFd;
        // As a library makes them: without the flag.
        let (read, write) = rustix::pipe::pipe().unwrap();
        let script = format!(
            "test ! -e /proc/self/fd/{} && test ! -e /proc/self/fd/{}",
            read.as_raw_fd(),
            write.as_raw_fd()
        );
        let command = Command::Argv(vec!["/bin/sh".into(), "-c".into(), script]);
        let mut child = spawn_command(&command, []).unwrap();
        assert!(child.wait().unwrap().success(), "the program has the pipe");
        // Skarn's own copies are as open as they were.
        assert!(rustix::io::fcntl_getfd(&read).is_ok() && rustix::io::fcntl_getfd(&write).is_ok());
    }

    #[test]
    fn spawned_children_are_reaped_and_get_the_cursor_env() {
        let command = Command::Argv(vec!["/bin/sh".into(), "-c".into(), "exit 3".into()]);
        let child = spawn_command(&command, []).unwrap();
        let mut children = vec![child];
        // Wait until the child exited, then reap it through the same path the loop uses.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reap_children(&mut children) == 0 {
            assert!(std::time::Instant::now() < deadline, "the child never exited");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(children.is_empty());

        let general = GeneralConfig {
            cursor_theme: Some("Adwaita".into()),
            cursor_size: Some(32),
            ..GeneralConfig::default()
        };
        assert_eq!(
            cursor_env(&general),
            vec![("XCURSOR_THEME", "Adwaita".to_string()), ("XCURSOR_SIZE", "32".to_string())]
        );
        assert_eq!(cursor_selection(&general), (Some("Adwaita".into()), Some(32)));
        assert!(cursor_env(&GeneralConfig::default()).is_empty());
        assert_eq!(cursor_selection(&GeneralConfig::default()), (None, None));
        let empty = GeneralConfig {
            cursor_theme: Some(String::new()),
            cursor_size: Some(0),
            ..GeneralConfig::default()
        };
        assert!(cursor_env(&empty).is_empty());
        assert_eq!(cursor_selection(&empty), (None, None));
    }

    #[test]
    fn line_column_counts_from_one() {
        assert_eq!(line_column("abc", 0), (1, 1));
        assert_eq!(line_column("abc\ndef", 4), (2, 1));
        assert_eq!(line_column("abc\ndef", 6), (2, 3));
        assert_eq!(line_column("abc", 99), (1, 4));
    }

    /// `config` through JSON and back, as `config-get` hands it out.
    fn through_json(config: &Config) -> Config {
        let json = serde_json::to_value(config).unwrap();
        serde_json::from_value(json.clone()).unwrap_or_else(|err| panic!("{err} reading back {json:#}"))
    }

    #[test]
    fn the_example_round_trips_through_json() {
        // `parse(example) == from_json(to_json(parse(example)))` (02 §18.3).
        let example = parse(include_str!("../../config.example.toml")).unwrap();
        assert_eq!(through_json(&example), example);
        assert_eq!(through_json(&Config::default()), Config::default());
    }

    #[test]
    fn every_table_round_trips_through_json_in_its_config_spellings() {
        let text = r##"
[general]
repeat_rate = 30
keyboard_layout = "us,se"
startup = ["qs -c skarn"]
env = { QT_QPA_PLATFORMTHEME = "qt6ct" }

[outputs."DP-1"]
mode = "3840x2160@144"
position = [0, 0]
scale = 1.5
transform = "90"
hdr = "auto"
sdr_white = 250
sdr_transfer = "srgb"
max_luminance = 1015
vrr = "auto"

[outputs."*"]
enabled = false
vrr = true

[binds]
"Super+Return" = { spawn = "kitty", repeat = true }
"Super+Shift+E" = "none"
"XF86AudioMute" = { spawn = ["wpctl", "set-mute", "@DEFAULT_AUDIO_SINK@", "toggle"], when-locked = true }

[decorations]
font = "Inter"
active_border = "#4c5a7880"

[input]
accel_profile = "flat"
virtual_devices = false

[capture]
clients = "portal"
indicator_previews = true

[workspaces]
on_other_output = "jump"

[workspaces.rules]
"1" = { name = "web", output = "DP-1", persistent = true }
"special:magic" = { output = "HDMI-A-1" }

[ipc]
allow = ["read", "window"]
sandboxed_read = ["org.example.Shell"]

[screenshot]
path = "~/Pictures/%Y/shot_%H%M%S.png"
tone_mapping = "clip"
tone_mapping_knee = 0.75
png_compression = "high"
ocr_language = "eng+swe"
colors = ["#ff0000", "#00ff0080"]
widths = [1.5, 3]
text_sizes = [12, 20]
window_snap = "client"

[idle]
wake_on_pointer = false

[lock]
color = "#102030"
recovery = "swaylock"

[panel]
outputs = ["DP-1"]
clock_format = "%T"

[panel.launcher]
favourites_file = "$XDG_STATE_HOME/favs.json"

[panel.weather]
latitude = 59.33
longitude = 18.07
"##;
        let config = parse(text).unwrap();
        assert_eq!(through_json(&config), config);

        let json = serde_json::to_value(&config).unwrap();
        let at = |key: &str| value_at(&json, key).cloned().unwrap_or_else(|| panic!("no {key}"));
        assert_eq!(at("panel.outputs"), serde_json::json!(["DP-1"]));
        assert_eq!(at("panel.clock_format"), "%T");
        assert_eq!(at("panel.launcher.favourites_file"), "$XDG_STATE_HOME/favs.json");
        assert_eq!(at("panel.weather.longitude"), 18.07);
        assert_eq!(at("panel.wallpaper.folder"), "$XDG_PICTURES_DIR/Wallpapers");
        assert_eq!(at("general.panel"), true);
        assert_eq!(at("decorations.accent"), "#3daee9ff");
        assert_eq!(at("general.repeat_rate"), 30);
        assert_eq!(at("general.env.QT_QPA_PLATFORMTHEME"), "qt6ct");
        assert_eq!(at("outputs.DP-1.hdr"), "auto");
        assert_eq!(at("outputs.DP-1.vrr"), "auto");
        assert_eq!(at("outputs.DP-1.sdr_transfer"), "srgb");
        assert_eq!(at("outputs.DP-1.scale"), 1.5);
        assert_eq!(at("outputs.*.vrr"), "on", "the old boolean reads back as its word");
        assert!(value_at(&json, "outputs.*.hdr").is_none(), "unwritten output fields remain inherited");
        let resolved = config.outputs["*"].inherit(&OutputConfig::default());
        assert_eq!(serde_json::to_value(resolved).unwrap()["hdr"], "off");
        assert_eq!(at("binds.Super+Shift+E"), "none");
        assert_eq!(
            at("binds.Super+Return"),
            serde_json::json!({ "spawn": { "command": "kitty" }, "repeat": true })
        );
        assert_eq!(at("decorations.active_border"), "#4c5a7880");
        assert_eq!(at("decorations.active_text"), "#fcfcfcff", "defaults are written out too");
        assert_eq!(at("input.accel_profile"), "flat");
        assert_eq!(at("capture.clients"), "portal");
        assert_eq!(at("workspaces.on_other_output"), "jump");
        assert_eq!(
            at("workspaces.rules.special:magic"),
            serde_json::json!({ "output": "HDMI-A-1", "persistent": false })
        );
        assert_eq!(at("ipc.allow"), serde_json::json!(["read", "window"]));
        assert_eq!(at("screenshot.path"), "~/Pictures/%Y/shot_%H%M%S.png");
        assert_eq!(at("screenshot.tone_mapping"), "clip");
        assert_eq!(at("screenshot.ocr_language"), "eng+swe");
        assert_eq!(at("screenshot.colors"), serde_json::json!(["#ff0000ff", "#00ff0080"]));
        assert_eq!(at("idle.wake_on_pointer"), false);
        assert_eq!(at("lock.color"), "#102030ff");
        assert_eq!(at("lock.recovery"), "swaylock");
        assert_eq!(value_at(&json, "outputs.HDMI-A-1"), None, "only the file's outputs");
    }

    #[test]
    fn dotted_keys_find_keys_that_hold_dots() {
        let root = serde_json::json!({
            "general": { "repeat_rate": 25 },
            "outputs": { "DP-1": { "scale": 1.25 }, "eDP.1": { "scale": 2 } },
            "binds": { "Super+Period": "exit", "Super+.": "close-window" },
        });
        assert_eq!(value_at(&root, "general.repeat_rate"), Some(&serde_json::json!(25)));
        assert_eq!(value_at(&root, "general"), Some(&serde_json::json!({ "repeat_rate": 25 })));
        assert_eq!(value_at(&root, "outputs.DP-1.scale"), Some(&serde_json::json!(1.25)));
        assert_eq!(value_at(&root, "outputs.eDP.1.scale"), Some(&serde_json::json!(2)));
        assert_eq!(value_at(&root, "binds.Super+.").and_then(|v| v.as_str()), Some("close-window"));
        assert_eq!(value_at(&root, "binds.Super+Period").and_then(|v| v.as_str()), Some("exit"));
        assert_eq!(value_at(&root, "general.repeat_rate.x"), None, "a number has no keys");
        assert_eq!(value_at(&root, "general.bogus"), None);
        assert_eq!(value_at(&root, "bogus"), None);
        assert_eq!(value_at(&root, ""), None);
    }

    #[test]
    fn the_effect_tables_round_trip_through_json() {
        let config = parse(
            "[blur]\nsize = 20\nxray = true\n\
             [[window_rule]]\napp_id = [\"a\", \"b.*\"]\nexclude = { title = \"t\", focused = true }\nopacity = 0.92\n\
             blur = \"client\"\nunset = [\"opacity_inactive\"]\n\
             [[layer_rule]]\nnamespace = \"rofi\"\nlayer = [\"top\", \"overlay\"]\nblur = true\nblur_radius = 8\n\
             [[panel_rule]]\nkind = [\"toast\", \"popups\"]\noutput = \"DP-1\"\nblur = false\nblur_xray = true\n",
        )
        .unwrap();
        assert_eq!(config.blur.size, 20.0);
        assert_eq!((config.window_rule.len(), config.layer_rule.len(), config.panel_rule.len()), (1, 1, 1));
        assert_eq!(through_json(&config), config);
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(
            json["window_rule"][0],
            serde_json::json!({
                "app_id": ["a", "b.*"], "exclude": { "title": "t", "focused": true },
                "opacity": 0.92, "blur": "client", "unset": ["opacity_inactive"]
            })
        );
        assert_eq!(json["layer_rule"][0]["layer"], serde_json::json!(["top", "overlay"]));
        assert_eq!(json["panel_rule"][0]["blur"], serde_json::json!(false));
        assert_eq!(json["blur"]["brightness"], serde_json::json!(0.8172));
        assert_eq!(through_json(&Config::default()).blur, crate::effects::config::BlurConfig::default());
    }

    #[test]
    fn rule_errors_name_the_line_and_column() {
        let err = |text: &str| parse(text).unwrap_err();
        // A misspelt key: serde lists the keys the table accepts.
        let error = err("[general]\n\n[[window_rule]]\napp_id = \"a\"\nopacty = 0.5\n");
        assert!(error.starts_with("line 5, column 1: unknown field `opacty`, expected one of `app_id`"), "{error}");
        // A key of another kind of rule.
        let error = err("[[layer_rule]]\nnamespace = \"a\"\nopacity_inactive = 0.5\n");
        assert!(error.starts_with("line 3, column 1: unknown field `opacity_inactive`"), "{error}");
        let error = err("[[panel_rule]]\nblur = \"client\"\n");
        assert!(error.starts_with("line 2, column 8:") && error.contains("does not apply to panel surfaces"), "{error}");
        // A value outside its range, at the value.
        let error = err("[[window_rule]]\nopacity = 0.09\n");
        assert_eq!(error, "line 2, column 11: opacity 0.09 is outside 0.1 ..= 1");
        let error = err("[blur]\nsize = 129\n");
        assert_eq!(error, "line 2, column 8: size 129 is outside 1 ..= 128");
        assert!(err("[blur]\npasses = 0\n").starts_with("line 2, column 10: passes 0 is outside 1 ..= 6"));
        assert!(err("[blur]\npasses = 7\n").starts_with("line 2, column 10: passes 7 is outside"));
        // A regular expression that does not compile points at the value.
        let error = err("[[window_rule]]\napp_id = \"(\"\n");
        assert_eq!(error, "line 2, column 10: invalid pattern \"(\": unclosed group");
        let error = err("[[window_rule]]\napp_id = [\"a\", \"[\"]\n");
        assert!(error.starts_with("line 2, column 10: invalid pattern \"[\""), "{error}");
        let error = err(&format!("[[window_rule]]\ntitle = \"{}\"\n", "a".repeat(513)));
        assert!(error.starts_with("line 2, column 9: pattern of 513 bytes"), "{error}");
        // Unknown names.
        assert!(err("[[window_rule]]\nunset = [\"opacty\"]\n").contains("unknown variant `opacty`"));
        assert!(err("[[layer_rule]]\nlayer = \"middle\"\n").contains("unknown variant `middle`"));
        assert!(err("[[panel_rule]]\nkind = \"popup\"\n").contains("unknown panel kind `popup`"));
        // Blur on for the lock screen: at the rule.
        let error = err("[[panel_rule]]\nopacity = 0.9\n\n[[panel_rule]]\nkind = \"lock\"\nblur = true\n");
        assert!(error.starts_with("line 4, column 1: panel_rule: nothing is drawn behind the lock screen"), "{error}");
        assert!(parse("[[panel_rule]]\nkind = \"lock\"\nopacity = 0.9\n").is_ok());
    }

    #[test]
    fn at_most_256_rules_in_all() {
        let rules = |windows: usize, layers: usize| {
            let mut text = "[[window_rule]]\nopacity = 0.9\n".repeat(windows);
            text.push_str(&"[[layer_rule]]\nopacity = 0.9\n".repeat(layers));
            text
        };
        assert!(parse(&rules(256, 0)).is_ok());
        assert!(parse(&rules(200, 56)).is_ok());
        let error = parse(&rules(257, 0)).unwrap_err();
        assert!(error.starts_with("line 513, column 1: window_rule: more than 256 rules"), "{error}");
        let error = parse(&rules(200, 57)).unwrap_err();
        assert!(error.starts_with("line 513, column 1: layer_rule: more than 256 rules"), "{error}");
    }

    #[test]
    fn a_rule_remembers_its_line() {
        let config = parse("\n[[window_rule]]\nopacity = 0.9\n\n[[window_rule]]\nopacity = 0.8\n[[panel_rule]]\nopacity = 0.7\n").unwrap();
        assert_eq!(
            (config.window_rule[0].line.0, config.window_rule[1].line.0, config.panel_rule[0].line.0),
            (2, 5, 7)
        );
    }
}
