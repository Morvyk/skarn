//! Configuration file (`$XDG_CONFIG_HOME/skarn/config.toml`), key bindings and live reload.
//!
//! See `config.example.toml` and `docs/HDR.md`. NOTE: stub; the real implementation replaces
//! the bodies while keeping this API.

#![allow(unused_variables, dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Deserialize;
use smithay::input::keyboard::{Keysym, ModifiersState};

use crate::color::{ColorMode, SdrTransfer};

/// Top-level configuration.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub general: GeneralConfig,
    /// Keyed by output name (`DP-1`, `HDMI-A-1`, ...) or `"*"` for defaults.
    pub outputs: BTreeMap<String, OutputConfig>,
    /// Key bindings: `"Super+Return" = { spawn = "kitty" }`, `"Super+Shift+E" = "exit"`.
    pub binds: BTreeMap<String, Action>,
}

/// `[general]`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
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
    /// Command run once at startup (e.g. a terminal or a bar).
    pub startup: Vec<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        GeneralConfig {
            cursor_theme: None,
            cursor_size: None,
            repeat_delay: 600,
            repeat_rate: 25,
            startup: Vec::new(),
        }
    }
}

/// `[outputs."DP-1"]`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// `false` disables the output.
    pub enabled: bool,
    /// `"3840x2160@144"` or `"3840x2160"`; the preferred mode when unset.
    pub mode: Option<String>,
    /// Logical position `[x, y]`; laid out left to right when unset.
    pub position: Option<[i32; 2]>,
    /// Integer scale factor.
    pub scale: Option<i32>,
    /// `"normal" | "90" | "180" | "270" | "flipped" | "flipped-90" | "flipped-180" | "flipped-270"`.
    pub transform: Option<String>,
    /// `"off" | "on" | "auto"`.
    pub hdr: ColorMode,
    /// Luminance of SDR white in HDR mode, cd/m².
    pub sdr_white: f32,
    /// `"gamma22" | "srgb"`: how sRGB content is decoded in HDR mode.
    pub sdr_transfer: SdrTransfer,
    /// Override of the display's maximum luminance for `HDR_OUTPUT_METADATA`, cd/m².
    pub max_luminance: Option<f32>,
    /// Override of the display's minimum luminance, cd/m².
    pub min_luminance: Option<f32>,
    /// Override of the maximum frame-average luminance, cd/m².
    pub max_fall: Option<f32>,
    /// Seconds to stay in HDR after the last HDR surface disappeared (`hdr = "auto"`).
    pub auto_hdr_timeout: f32,
    /// Variable refresh rate (later milestone; parsed and ignored for now).
    pub vrr: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        OutputConfig {
            enabled: true,
            mode: None,
            position: None,
            scale: None,
            transform: None,
            hdr: ColorMode::Sdr,
            sdr_white: crate::color::OutputColorState::DEFAULT_SDR_WHITE,
            sdr_transfer: SdrTransfer::Gamma22,
            max_luminance: None,
            min_luminance: None,
            max_fall: None,
            auto_hdr_timeout: 3.0,
            vrr: false,
        }
    }
}

/// What a key binding does.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case", untagged)]
pub enum Action {
    /// A bare string: `"exit"`, `"close-window"`, `"reload-config"`.
    Named(NamedAction),
    /// `{ spawn = "kitty" }` or `{ spawn = ["kitty", "--single-instance"] }`.
    Spawn { spawn: Command },
    /// `{ vt = 2 }`.
    Vt { vt: i32 },
    /// `{ toggle-hdr = "DP-1" }` (or `"*"` for the output under the pointer).
    ToggleHdr {
        #[serde(rename = "toggle-hdr")]
        toggle_hdr: String,
    },
}

/// Bare-string actions.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NamedAction {
    Exit,
    CloseWindow,
    ReloadConfig,
}

/// A command line: a single string is run through `sh -c`, a list is exec'd directly.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum Command {
    Shell(String),
    Argv(Vec<String>),
}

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
}

impl Keybind {
    /// Whether the binding matches the modifier state and keysyms of a key press.
    pub fn matches(&self, mods: &ModifiersState, raw_latin_sym: Option<Keysym>, modified_sym: Keysym) -> bool {
        todo!()
    }
}

/// Parses `"Super+Shift+E"` style chords. Modifier names: `Super`/`Logo`/`Mod4`/`Win`,
/// `Shift`, `Ctrl`/`Control`, `Alt`/`Mod1`; the key is an xkb keysym name (case-insensitive,
/// e.g. `Return`, `e`, `F2`, `XF86AudioMute`).
pub fn parse_keybind(chord: &str, action: Action) -> Result<Keybind, String> {
    todo!()
}

/// The path of the config file (`$XDG_CONFIG_HOME/skarn/config.toml` or `~/.config/...`).
pub fn config_path() -> PathBuf {
    todo!()
}

/// Loads and parses the config file; a missing file yields the defaults.
pub fn load(path: &std::path::Path) -> Result<Config, String> {
    todo!()
}

/// The built-in bindings used when the config has no `[binds]` table: `Super+Shift+E` exits.
pub fn default_binds() -> Vec<Keybind> {
    todo!()
}

/// Bindings compiled from a config (or the defaults).
pub fn compile_binds(config: &Config) -> Vec<Keybind> {
    todo!()
}

impl crate::state::Skarn {
    /// Applies the input-related parts of `config`: key bindings, keyboard repeat, cursor
    /// theme/size. Output settings are applied by [`crate::state::Skarn::apply_config`].
    pub fn apply_input_config(&mut self, config: &Config) {
        let _ = config;
    }
}
