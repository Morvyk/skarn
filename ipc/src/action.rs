//! The one action vocabulary (02 §9, contract A1, 00 §1.4): what `[binds]`, the IPC methods
//! `action` and `batch`, and `skarn msg` all run.
//!
//! An action is written the same way in TOML and in JSON, in three forms:
//!
//! * a string, every field at its default: `"close-window"`;
//! * a one-key table whose value is a table of fields: `{ focus-window = { app_id = "firefox" } }`,
//!   `{"focus-window":{"app_id":"firefox"}}`;
//! * a one-key table whose value is not a table, the action's **primary field**:
//!   `{ focus-workspace = 3 }`, `{"focus-workspace":3}`.
//!
//! A table with more than one key, an unknown action name, an unknown field, a scalar for an action
//! without a primary field, or a missing required field is an error. [`Action`] serialises in the
//! canonical form `{"name":{fields}}`, with `None` fields left out.
//!
//! The `Deserialize` of [`Action`] is written by hand: the input, from any format, is read into a
//! `serde_json::Value`, the three forms are normalised to `{"name":{…}}` with
//! [`Action::primary_field`], and the result goes through the derived deserialiser. Because the
//! normalisation goes through `serde_json::Value`, the TOML config and the socket get exactly the
//! same rules, and toml still reports the span of the whole action value.
//!
//! The semantics of each action belong to the package 00 §1.4 names; this crate only knows its
//! shape, its [`Class`], whether a key bind may use it ([`Action::bindable`]) and whether it is a
//! pointer bind's ([`Action::pointer_only`]).

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer, Unexpected, Visitor};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::class::Class;
use crate::model::{ConfigInfo, Rect, ScreenshotInfo};
use crate::{OutputName, WindowId, WorkspaceId};

/// Declares a keyword enum: a closed set of kebab-case words with `as_str`, `Display`, `FromStr`
/// and string serde, so the config, the socket and the CLI share one spelling.
macro_rules! keyword_enum {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident { $( $(#[$vmeta:meta])* $variant:ident = $word:literal ),+ $(,)? }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        $vis enum $name { $( $(#[$vmeta])* $variant ),+ }

        impl $name {
            /// Every value, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// The wire spelling.
            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => $word),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<$name, String> {
                match s {
                    $($word => Ok($name::$variant),)+
                    _ => Err(format!(
                        concat!("unknown ", stringify!($name), " `{}`, expected one of: {}"),
                        s,
                        [$($word),+].join(", ")
                    )),
                }
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<$name, D::Error> {
                let word = String::deserialize(deserializer)?;
                word.parse().map_err(de::Error::custom)
            }
        }
    };
}

keyword_enum! {
    /// A direction on the screen.
    pub enum Direction { Left = "left", Right = "right", Up = "up", Down = "down" }
}

keyword_enum! {
    /// A signal for `kill-window`.
    pub enum Signal {
        Kill = "kill", Term = "term", Int = "int", Hup = "hup", Quit = "quit", Stop = "stop",
        Cont = "cont", Usr1 = "usr1", Usr2 = "usr2",
    }
}

keyword_enum! {
    /// What a synthetic key does; also the state of a `bind-triggered` event (press or release).
    pub enum KeyState {
        Press = "press",
        Release = "release",
        /// Press, then release.
        Tap = "tap",
    }
}

keyword_enum! {
    /// What a synthetic button does.
    pub enum ButtonState {
        Press = "press",
        Release = "release",
        /// Press, then release.
        Click = "click",
    }
}

keyword_enum! {
    /// The source of a synthetic scroll.
    pub enum ScrollSource { Wheel = "wheel", Finger = "finger", Continuous = "continuous" }
}

keyword_enum! {
    /// What `set-window-blur` asks for (EFX contract §8.1): a setting that wins over the rules until
    /// `reset`, or until the window closes.
    pub enum BlurState {
        On = "on",
        Off = "off",
        /// Only where the client asks for blur, whatever `[blur] client_requests` says.
        Client = "client",
        /// Off when the window is blurred now, on otherwise.
        Toggle = "toggle",
        /// Back to the rules.
        Reset = "reset",
    }
}

/// The opacity `set-window-opacity` sets: a number from 0.1 to 1.0, or the word `reset` (the
/// rules' opacity again). A window's three opacity variants (focused, inactive, fullscreen) all
/// take it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OpacityArg {
    Set(f64),
    Reset,
}

impl OpacityArg {
    /// The smallest opacity a window may be given, as the config's `opacity` fields.
    pub const MIN: f64 = 0.1;
}

impl Serialize for OpacityArg {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            OpacityArg::Set(opacity) => serializer.serialize_f64(*opacity),
            OpacityArg::Reset => serializer.serialize_str("reset"),
        }
    }
}

impl<'de> Deserialize<'de> for OpacityArg {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<OpacityArg, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(word) if word == "reset" => Ok(OpacityArg::Reset),
            Value::Number(number) => number
                .as_f64()
                .map(OpacityArg::Set)
                .ok_or_else(|| de::Error::custom("the opacity is not a number")),
            other => Err(de::Error::custom(format!(
                "expected an opacity from 0.1 to 1.0 or \"reset\", found {other}"
            ))),
        }
    }
}

keyword_enum! {
    /// What `panel-toggle` opens on the native panel (S2 contract A5): the bar's popups, and the
    /// clipboard manager, the wallpaper picker and the power grid.
    pub enum PanelPopupName {
        Launcher = "launcher",
        Calendar = "calendar",
        Notifications = "notifications",
        Mixer = "mixer",
        ControlCentre = "control-centre",
        Network = "network",
        Bluetooth = "bluetooth",
        Clipboard = "clipboard",
        Wallpaper = "wallpaper",
        Power = "power",
    }
}

keyword_enum! {
    /// Which default device `volume` and `toggle-mute` act on: the sink (`output`, the default)
    /// or the source (`input`).
    #[derive(Default)]
    pub enum AudioTarget { #[default] Output = "output", Input = "input" }
}

keyword_enum! {
    /// Which way `switch-window` goes: `forward` to the next window in most-recently-used order,
    /// `backward` to the last.
    #[derive(Default)]
    pub enum SwitchDirection { #[default] Forward = "forward", Backward = "backward" }
}

keyword_enum! {
    /// Where `snap-window` puts a window: a zone of its output, or a direction from where it is
    /// (`Super+Arrow`), or back to where it was.
    pub enum SnapTarget {
        Left = "left",
        Right = "right",
        Up = "up",
        Down = "down",
        Maximize = "maximize",
        TopLeft = "top-left",
        TopRight = "top-right",
        BottomLeft = "bottom-left",
        BottomRight = "bottom-right",
        Restore = "restore",
    }
}

keyword_enum! {
    /// What `media` asks the preferred player to do.
    pub enum MediaCommand { PlayPause = "play-pause", Next = "next", Previous = "previous", Stop = "stop" }
}

/// Which workspaces a relative workspace reference counts (01 §3.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RelScope {
    /// `"+1"`: existing numbered workspaces of the focused output, wrapping.
    Output,
    /// `"e+1"`: existing numbered workspaces of every output, wrapping.
    Any,
    /// `"r+1"`: the focused output's active number ± N, existing or not, clamped.
    Numbers,
}

impl RelScope {
    /// What the reference is written with before its sign.
    pub fn prefix(self) -> &'static str {
        match self {
            RelScope::Output => "",
            RelScope::Any => "e",
            RelScope::Numbers => "r",
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Argument types (02 §9.2)

/// `"on"`, `"off"` or `"toggle"` (also `true` and `false`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Toggle {
    On,
    Off,
    #[default]
    Toggle,
}

impl Toggle {
    pub fn as_str(self) -> &'static str {
        match self {
            Toggle::On => "on",
            Toggle::Off => "off",
            Toggle::Toggle => "toggle",
        }
    }

    /// The new state of something that is `current` now.
    pub fn apply(self, current: bool) -> bool {
        match self {
            Toggle::On => true,
            Toggle::Off => false,
            Toggle::Toggle => !current,
        }
    }
}

impl fmt::Display for Toggle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Toggle {
    type Err = String;
    fn from_str(s: &str) -> Result<Toggle, String> {
        match s {
            "on" | "true" => Ok(Toggle::On),
            "off" | "false" => Ok(Toggle::Off),
            "toggle" => Ok(Toggle::Toggle),
            _ => Err(format!("unknown state `{s}`, expected on, off or toggle")),
        }
    }
}

impl Serialize for Toggle {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Toggle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Toggle, D::Error> {
        struct ToggleVisitor;
        impl Visitor<'_> for ToggleVisitor {
            type Value = Toggle;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"on\", \"off\", \"toggle\" or a boolean")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Toggle, E> {
                Ok(if v { Toggle::On } else { Toggle::Off })
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Toggle, E> {
                v.parse().map_err(E::custom)
            }
        }
        deserializer.deserialize_any(ToggleVisitor)
    }
}

/// An output: `"DP-1"`, `"focused"`, `"*"` (all outputs, only where an action says so),
/// `"left"`, `"right"`, `"up"`, `"down"` (the neighbour of the focused output), `"next"`,
/// `"previous"`.
///
/// In `toggle-hdr`, `"*"` keeps its old meaning, the output under the pointer (00 §1.4).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum OutputRef {
    Name(OutputName),
    Focused,
    All,
    Direction(Direction),
    Next,
    Previous,
}

impl fmt::Display for OutputRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutputRef::Name(name) => f.write_str(name),
            OutputRef::Focused => f.write_str("focused"),
            OutputRef::All => f.write_str("*"),
            OutputRef::Direction(direction) => f.write_str(direction.as_str()),
            OutputRef::Next => f.write_str("next"),
            OutputRef::Previous => f.write_str("previous"),
        }
    }
}

impl FromStr for OutputRef {
    type Err = String;
    fn from_str(s: &str) -> Result<OutputRef, String> {
        Ok(match s {
            "" => return Err("an output name must not be empty".into()),
            "focused" => OutputRef::Focused,
            "*" => OutputRef::All,
            "next" => OutputRef::Next,
            "previous" => OutputRef::Previous,
            _ => match s.parse::<Direction>() {
                Ok(direction) => OutputRef::Direction(direction),
                Err(_) => OutputRef::Name(s.to_owned()),
            },
        })
    }
}

/// A workspace, in the selector grammar of Hyprland (01 §3.4, contract A3):
///
/// | Written | Meaning |
/// |---------|---------|
/// | `3`, `"3"` | numbered workspace 3 (1 … 9999) |
/// | `"name:web"` | the numbered workspace named "web" |
/// | `"special"` | the special workspace called "special" |
/// | `"special:magic"` | the special workspace "magic" |
/// | `"+1"`, `"-2"` | next/previous existing numbered workspace on the output (wrapping) |
/// | `"r+1"`, `"r-1"` | next/previous number on the output, existing or not |
/// | `"e+1"`, `"e-1"` | next/previous existing numbered workspace on any output |
/// | `"previous"` | the output's previously active workspace |
/// | `"empty"` | the lowest-numbered empty numbered workspace |
///
/// A workspace's IPC id (`"3"`, `"special:magic"`, contract A4) is one of these references. There
/// is no `"id:K"`. WM's `src/workspace/reference.rs` resolves them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum WorkspaceRef {
    Number(u32),
    Name(String),
    Special(String),
    Relative { delta: i32, scope: RelScope },
    Previous,
    Empty,
}

impl WorkspaceRef {
    /// The largest workspace number.
    pub const MAX_NUMBER: u32 = 9999;
    /// The name of the bare `"special"` workspace.
    pub const DEFAULT_SPECIAL: &'static str = "special";

    fn number(n: i64) -> Result<WorkspaceRef, String> {
        match u32::try_from(n) {
            Ok(n) if (1..=Self::MAX_NUMBER).contains(&n) => Ok(WorkspaceRef::Number(n)),
            _ => Err(format!("workspace number {n} is outside 1…{}", Self::MAX_NUMBER)),
        }
    }
}

impl fmt::Display for WorkspaceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkspaceRef::Number(n) => write!(f, "{n}"),
            WorkspaceRef::Name(name) => write!(f, "name:{name}"),
            WorkspaceRef::Special(name) => write!(f, "special:{name}"),
            WorkspaceRef::Relative { delta, scope } => write!(f, "{}{delta:+}", scope.prefix()),
            WorkspaceRef::Previous => f.write_str("previous"),
            WorkspaceRef::Empty => f.write_str("empty"),
        }
    }
}

impl FromStr for WorkspaceRef {
    type Err = String;
    fn from_str(s: &str) -> Result<WorkspaceRef, String> {
        if s.is_empty() {
            return Err("a workspace reference must not be empty".into());
        }
        if let Some(name) = s.strip_prefix("name:") {
            if name.is_empty() {
                return Err("`name:` needs a name".into());
            }
            return Ok(WorkspaceRef::Name(name.to_owned()));
        }
        if s == "special" {
            return Ok(WorkspaceRef::Special(WorkspaceRef::DEFAULT_SPECIAL.to_owned()));
        }
        if let Some(name) = s.strip_prefix("special:") {
            if name.is_empty() {
                return Err("`special:` needs a name".into());
            }
            return Ok(WorkspaceRef::Special(name.to_owned()));
        }
        match s {
            "previous" => return Ok(WorkspaceRef::Previous),
            "empty" => return Ok(WorkspaceRef::Empty),
            _ => {}
        }
        let (scope, rest) = match s.as_bytes()[0] {
            b'e' => (RelScope::Any, &s[1..]),
            b'r' => (RelScope::Numbers, &s[1..]),
            _ => (RelScope::Output, s),
        };
        if rest.starts_with(['+', '-']) {
            let delta: i32 = rest.parse().map_err(|_| format!("bad relative workspace `{s}`"))?;
            if delta == 0 || delta.unsigned_abs() > WorkspaceRef::MAX_NUMBER {
                return Err(format!(
                    "relative workspace `{s}` must move by 1…{}",
                    WorkspaceRef::MAX_NUMBER
                ));
            }
            return Ok(WorkspaceRef::Relative { delta, scope });
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            let n: i64 = s.parse().map_err(|_| format!("workspace number `{s}` is too large"))?;
            return WorkspaceRef::number(n);
        }
        Err(format!(
            "unknown workspace reference `{s}`: expected a number, name:NAME, special, special:NAME, \
             +N, -N, e+N, r+N, previous or empty"
        ))
    }
}

/// A length for `resize-window`: `800` (logical pixels), `"+50"`/`"-50"` (relative), `"50%"` (of
/// the output's work area).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Dimension {
    Absolute(i32),
    Relative(i32),
    Percent(f64),
}

impl fmt::Display for Dimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Dimension::Absolute(n) => write!(f, "{n}"),
            Dimension::Relative(n) => write!(f, "{n:+}"),
            Dimension::Percent(p) => write!(f, "{p}%"),
        }
    }
}

impl FromStr for Dimension {
    type Err = String;
    fn from_str(s: &str) -> Result<Dimension, String> {
        let bad = || format!("bad length `{s}`: expected 800, +50, -50 or 50%");
        if let Some(percent) = s.strip_suffix('%') {
            let p: f64 = percent.parse().map_err(|_| bad())?;
            if !(p.is_finite() && p > 0.0 && p <= 100.0) {
                return Err(format!("percentage `{s}` must be above 0 and at most 100"));
            }
            return Ok(Dimension::Percent(p));
        }
        let n: i32 = s.parse().map_err(|_| bad())?;
        if s.starts_with(['+', '-']) {
            Ok(Dimension::Relative(n))
        } else {
            Ok(Dimension::Absolute(n))
        }
    }
}

/// A change of volume for `volume`, in percent points: `"+5"` and `"-5"` move it by 1…100, `"40"`
/// sets it (0…100). Always a string, so a bare `5` cannot be mistaken for a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VolumeChange {
    Raise(u8),
    Lower(u8),
    Set(u8),
}

impl fmt::Display for VolumeChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VolumeChange::Raise(n) => write!(f, "+{n}"),
            VolumeChange::Lower(n) => write!(f, "-{n}"),
            VolumeChange::Set(n) => write!(f, "{n}"),
        }
    }
}

impl FromStr for VolumeChange {
    type Err = String;
    fn from_str(s: &str) -> Result<VolumeChange, String> {
        let bad = || format!("bad volume change `{s}`: expected \"+N\" or \"-N\" (1…100) or \"N\" (0…100)");
        let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let n: u8 = digits.parse().map_err(|_| bad())?;
        match s.as_bytes()[0] {
            b'+' if (1..=100).contains(&n) => Ok(VolumeChange::Raise(n)),
            b'-' if (1..=100).contains(&n) => Ok(VolumeChange::Lower(n)),
            b'+' | b'-' => Err(bad()),
            _ if n <= 100 => Ok(VolumeChange::Set(n)),
            _ => Err(bad()),
        }
    }
}

/// A change of an output's zoom for `zoom`, in percent: `"+25"` shows everything a quarter larger
/// than it is shown now and `"-25"` undoes exactly that (steps of 1…100); `"200"` shows it twice
/// as large as it is, and `"100"` as it is (100…3200). Always a string, so a bare `25` cannot be
/// mistaken for a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ZoomChange {
    In(u16),
    Out(u16),
    Set(u16),
}

impl ZoomChange {
    /// The most `Set` holds: 32 times.
    pub const MAX: u16 = 3200;
}

impl fmt::Display for ZoomChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZoomChange::In(n) => write!(f, "+{n}"),
            ZoomChange::Out(n) => write!(f, "-{n}"),
            ZoomChange::Set(n) => write!(f, "{n}"),
        }
    }
}

impl FromStr for ZoomChange {
    type Err = String;
    fn from_str(s: &str) -> Result<ZoomChange, String> {
        let bad = || format!("bad zoom change `{s}`: expected \"+N\" or \"-N\" (1…100) or \"N\" (100…3200)");
        let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        let n: u16 = digits.parse().map_err(|_| bad())?;
        match s.as_bytes()[0] {
            b'+' if (1..=100).contains(&n) => Ok(ZoomChange::In(n)),
            b'-' if (1..=100).contains(&n) => Ok(ZoomChange::Out(n)),
            b'+' | b'-' => Err(bad()),
            _ if (100..=ZoomChange::MAX).contains(&n) => Ok(ZoomChange::Set(n)),
            _ => Err(bad()),
        }
    }
}

/// A keyboard layout: `"next"`, `"prev"`, an index, or a layout name (short `"se"` or full
/// `"Swedish"`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LayoutRef {
    Next,
    Prev,
    Index(u32),
    Name(String),
}

impl fmt::Display for LayoutRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LayoutRef::Next => f.write_str("next"),
            LayoutRef::Prev => f.write_str("prev"),
            LayoutRef::Index(index) => write!(f, "{index}"),
            LayoutRef::Name(name) => f.write_str(name),
        }
    }
}

impl FromStr for LayoutRef {
    type Err = String;
    fn from_str(s: &str) -> Result<LayoutRef, String> {
        Ok(match s {
            "" => return Err("a layout must not be empty".into()),
            "next" => LayoutRef::Next,
            "prev" => LayoutRef::Prev,
            _ if s.bytes().all(|b| b.is_ascii_digit()) => {
                LayoutRef::Index(s.parse().map_err(|_| format!("layout index `{s}` is too large"))?)
            }
            _ => LayoutRef::Name(s.to_owned()),
        })
    }
}

/// A mouse button: `"left"` (BTN_LEFT), `"right"`, `"middle"`, `"back"`, `"forward"`, or an
/// evdev code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
    Back,
    Forward,
    Code(u32),
}

impl Button {
    /// The evdev code (`linux/input-event-codes.h`).
    pub fn code(self) -> u32 {
        match self {
            Button::Left => 0x110,
            Button::Right => 0x111,
            Button::Middle => 0x112,
            Button::Back => 0x113,
            Button::Forward => 0x114,
            Button::Code(code) => code,
        }
    }
}

impl fmt::Display for Button {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Button::Left => f.write_str("left"),
            Button::Right => f.write_str("right"),
            Button::Middle => f.write_str("middle"),
            Button::Back => f.write_str("back"),
            Button::Forward => f.write_str("forward"),
            Button::Code(code) => write!(f, "{code}"),
        }
    }
}

impl FromStr for Button {
    type Err = String;
    fn from_str(s: &str) -> Result<Button, String> {
        Ok(match s {
            "left" => Button::Left,
            "right" => Button::Right,
            "middle" => Button::Middle,
            "back" => Button::Back,
            "forward" => Button::Forward,
            _ if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
                Button::Code(s.parse().map_err(|_| format!("button code `{s}` is too large"))?)
            }
            _ => {
                return Err(format!(
                    "unknown button `{s}`: expected left, right, middle, back, forward or a code"
                ));
            }
        })
    }
}

/// One key chord (`"ctrl+shift+t"`) or several, pressed in order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KeySeq {
    One(String),
    Many(Vec<String>),
}

impl KeySeq {
    /// The chords in order.
    pub fn chords(&self) -> &[String] {
        match self {
            KeySeq::One(chord) => std::slice::from_ref(chord),
            KeySeq::Many(chords) => chords,
        }
    }
}

/// A command line: a string is run through `sh -c`, a list is exec'd directly.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Command {
    Shell(String),
    Argv(Vec<String>),
}

impl fmt::Display for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Command::Shell(line) => f.write_str(line),
            Command::Argv(argv) => f.write_str(&argv.join(" ")),
        }
    }
}

/// What a screenshot takes (contract A17): `"interactive"` (the editor), `"focused-output"`,
/// `"all-outputs"`, `"focused-window"`, `{"output": name}`, `{"window": id}`, or
/// `{"region": {x, y, width, height}}` in global logical pixels. 03's `"region"`, `"output"`,
/// `"window"` and `"all"` spellings are not accepted.
///
/// The derived serde (`remote = "Self"`) reads the object forms; the keywords go through
/// `FromStr`, so `"region"` is refused as an unknown target rather than as a malformed object.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "kebab-case")]
pub enum ShotTarget {
    #[default]
    Interactive,
    FocusedOutput,
    AllOutputs,
    FocusedWindow,
    Output(OutputName),
    Window(WindowId),
    Region(Rect),
}

impl ShotTarget {
    /// `edit` may go with this target: it opens the editor with it preselected.
    pub fn editable(&self) -> bool {
        matches!(
            self,
            ShotTarget::FocusedOutput | ShotTarget::FocusedWindow | ShotTarget::AllOutputs
        )
    }

    /// A window target, the only kind `decorations` goes with.
    pub fn is_window(&self) -> bool {
        matches!(self, ShotTarget::FocusedWindow | ShotTarget::Window(_))
    }
}

impl FromStr for ShotTarget {
    type Err = String;
    /// The keyword targets; the others are objects.
    fn from_str(s: &str) -> Result<ShotTarget, String> {
        match s {
            "interactive" => Ok(ShotTarget::Interactive),
            "focused-output" => Ok(ShotTarget::FocusedOutput),
            "all-outputs" => Ok(ShotTarget::AllOutputs),
            "focused-window" => Ok(ShotTarget::FocusedWindow),
            _ => Err(format!(
                "unknown screenshot target `{s}`: expected interactive, focused-output, all-outputs, \
                 focused-window, {{output = NAME}}, {{window = ID}} or {{region = {{x, y, width, height}}}}"
            )),
        }
    }
}

impl Serialize for ShotTarget {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ShotTarget::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for ShotTarget {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<ShotTarget, D::Error> {
        match Value::deserialize(deserializer)? {
            Value::String(word) => word.parse().map_err(de::Error::custom),
            object @ Value::Object(_) => ShotTarget::deserialize(object).map_err(de::Error::custom),
            other => Err(de::Error::custom(format!(
                "expected a screenshot target, found {other}"
            ))),
        }
    }
}

/// The `screenshot` action (contract A17, 03 §14.2). It behaves as a bind: deliveries come from
/// `[screenshot]`, overridden key by key by `save`, `clipboard` and `notify`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotAction {
    #[serde(default)]
    pub target: ShotTarget,
    /// With `focused-output`, `focused-window` or `all-outputs`: open the editor with that
    /// preselected. With any other target it is an error.
    #[serde(default)]
    pub edit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clipboard: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify: Option<bool>,
}

/// The runtime override `configure-output` applies over `[outputs]`, in the config's own spellings;
/// Skarn validates the values as the config does.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigureOutput {
    pub output: OutputName,
    /// `"3840x2160@144"`, `"3840x2160"` or `"max"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<f64>,
    /// `"normal"`, `"90"`, …, `"flipped-270"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
    /// Logical `[x, y]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `"off"`, `"on"` or `"auto"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrr: Option<String>,
    /// Whether a fullscreen window that asks for it may tear on the output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tearing: Option<bool>,
    /// The output whose picture this one shows instead of being a screen of its own;
    /// `clear = ["mirror"]` makes it a screen of its own again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    /// The monitor's ICC profile, a file (an absolute path, or one under `~/`): what SDR content
    /// is converted to. `clear = ["icc_profile"]` ends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icc_profile: Option<String>,
    /// `"off"`, `"on"` or `"auto"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdr: Option<String>,
    /// cd/m².
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdr_white: Option<f32>,
    /// Final linear-light presentation multiplier, 0.05 ..= 1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brightness: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdr_transfer: Option<String>,
    /// Saturation of SDR content in HDR mode, 0.0 ..= 2.0 (1.0: exact). HDR content is never
    /// touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdr_saturation: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_hdr_timeout: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_luminance: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_luminance: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fall: Option<f32>,
    /// Explicitly unset nullable settings, independently of other overrides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clear: Vec<String>,
    /// Drop the override: the output goes back to `[outputs]`.
    #[serde(default)]
    pub reset: bool,
}

// ---------------------------------------------------------------------------------------------
// String-or-number serde for the argument types.

macro_rules! string_serde {
    ($name:ident, $expecting:literal) => {
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<$name, D::Error> {
                let word = String::deserialize(deserializer)
                    .map_err(|_| de::Error::invalid_type(Unexpected::Other("not a string"), &$expecting))?;
                word.parse().map_err(de::Error::custom)
            }
        }
    };
}

string_serde!(
    OutputRef,
    "an output name, \"focused\", \"*\", a direction, \"next\" or \"previous\""
);

impl Serialize for OutputRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

string_serde!(VolumeChange, "a volume change: \"+N\", \"-N\" or \"N\"");

string_serde!(ZoomChange, "a zoom change: \"+N\", \"-N\" or \"N\"");

impl Serialize for ZoomChange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl Serialize for VolumeChange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// A visitor for types written as a string or an integer: `Int` builds from an integer, strings
/// go through `FromStr`.
struct StrOrInt<T> {
    expecting: &'static str,
    int: fn(i64) -> Result<T, String>,
}

impl<T: FromStr<Err = String>> Visitor<'_> for StrOrInt<T> {
    type Value = T;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.expecting)
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<T, E> {
        (self.int)(v).map_err(E::custom)
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<T, E> {
        let v = i64::try_from(v).map_err(|_| E::custom(format!("{v} is too large")))?;
        (self.int)(v).map_err(E::custom)
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<T, E> {
        v.parse().map_err(E::custom)
    }
}

impl Serialize for WorkspaceRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            WorkspaceRef::Number(n) => serializer.serialize_u32(*n),
            other => serializer.collect_str(other),
        }
    }
}

impl<'de> Deserialize<'de> for WorkspaceRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<WorkspaceRef, D::Error> {
        deserializer.deserialize_any(StrOrInt {
            expecting: "a workspace number or reference",
            int: WorkspaceRef::number,
        })
    }
}

impl Serialize for Dimension {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Dimension::Absolute(n) => serializer.serialize_i32(*n),
            other => serializer.collect_str(other),
        }
    }
}

impl<'de> Deserialize<'de> for Dimension {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Dimension, D::Error> {
        fn int(n: i64) -> Result<Dimension, String> {
            i32::try_from(n)
                .map(Dimension::Absolute)
                .map_err(|_| format!("length {n} is out of range"))
        }
        deserializer.deserialize_any(StrOrInt {
            expecting: "a length: 800, \"+50\", \"-50\" or \"50%\"",
            int,
        })
    }
}

impl Serialize for LayoutRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            LayoutRef::Index(index) => serializer.serialize_u32(*index),
            other => serializer.collect_str(other),
        }
    }
}

impl<'de> Deserialize<'de> for LayoutRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<LayoutRef, D::Error> {
        fn int(n: i64) -> Result<LayoutRef, String> {
            u32::try_from(n)
                .map(LayoutRef::Index)
                .map_err(|_| format!("layout index {n} is out of range"))
        }
        deserializer.deserialize_any(StrOrInt {
            expecting: "\"next\", \"prev\", an index or a layout name",
            int,
        })
    }
}

impl Serialize for Button {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Button::Code(code) => serializer.serialize_u32(*code),
            other => serializer.collect_str(other),
        }
    }
}

impl<'de> Deserialize<'de> for Button {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Button, D::Error> {
        fn int(n: i64) -> Result<Button, String> {
            u32::try_from(n)
                .map(Button::Code)
                .map_err(|_| format!("button code {n} is out of range"))
        }
        deserializer.deserialize_any(StrOrInt {
            expecting: "a button name or an evdev code",
            int,
        })
    }
}

/// A field that must be present but may be `null` (`rename-workspace`'s `name`).
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(deserializer)
}

fn yes() -> bool {
    true
}

fn toggle_on() -> Toggle {
    Toggle::On
}

fn all_outputs() -> OutputRef {
    OutputRef::All
}

fn focused_output() -> OutputRef {
    OutputRef::Focused
}

fn default_special() -> String {
    WorkspaceRef::DEFAULT_SPECIAL.to_owned()
}

fn is_null(value: &Value) -> bool {
    value.is_null()
}

// ---------------------------------------------------------------------------------------------
// The action

/// Every action of 00 §1.4. Fields are snake_case, names kebab-case. `id` is the window a window
/// action acts on (an ext-foreign-toplevel identifier); when it is left out the action acts on
/// the window holding the keyboard focus.
///
/// The derived serde (with `remote = "Self"`) is the canonical `{"name":{fields}}` form; the
/// public `Deserialize` accepts the three written forms (see the module docs).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Action {
    // Session and processes.
    /// End Skarn.
    Exit {},
    /// Switch to a virtual terminal.
    Vt {
        vt: i32,
    },
    /// Reload the config file.
    ReloadConfig {},
    /// Start a program, with Skarn's child environment plus `env`.
    Spawn {
        command: Command,
        /// An absolute working directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, String>>,
    },
    /// Send a `custom` event to subscribers of the `custom` topic.
    EmitEvent {
        /// 1–64 bytes of `[a-z0-9._-]`.
        name: String,
        #[serde(default, skip_serializing_if = "is_null")]
        data: Value,
    },

    // Windows.
    /// Focus a window chosen by id, exact app id or title substring (at least one).
    FocusWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<String>,
        /// A case-insensitive substring of the title.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default = "yes")]
        raise: bool,
        #[serde(default)]
        warp_pointer: bool,
    },
    FocusWindowDirection {
        direction: Direction,
    },
    /// The most recently active window other than the active one (Alt-Tab toggle).
    FocusWindowPrevious {},
    /// Focus the least recently used window, minimized ones first.
    CycleWindow {},
    /// Open the window switcher on the next (or last) window in most-recently-used order, or
    /// move it on when it is open; it confirms when the keys that opened it come up.
    SwitchWindow {
        #[serde(default)]
        direction: SwitchDirection,
    },
    CloseWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    KillWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default = "kill")]
        signal: Signal,
    },
    MoveWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        x: i32,
        y: i32,
        #[serde(default)]
        relative: bool,
    },
    ResizeWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        width: Dimension,
        height: Dimension,
    },
    SetWindowGeometry {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Centre a window in its output's work area (`center-window` is an alias).
    CentreWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    MaximizeWindow {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Maximize the focused window, or restore it.
    ToggleMaximize {},
    FullscreenWindow {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<OutputRef>,
    },
    /// Make the focused window fullscreen on its output, or restore it.
    ToggleFullscreen {},
    /// Hide a window (`state = "off"` restores it).
    MinimizeWindow {
        #[serde(default = "toggle_on")]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Restore a window; without `id`, the most recently minimized one.
    RestoreWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    RaiseWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    LowerWindow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    SetWindowUrgent {
        #[serde(default = "toggle_on")]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    TagWindow {
        tag: String,
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Set the opacity of a window over its rules' (all three variants), or `"reset"` it. It lasts
    /// until reset or until the window closes, and survives a config reload.
    SetWindowOpacity {
        opacity: OpacityArg,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Set the blur behind a window over its rules', or `"reset"` it. Same lifetime as
    /// `set-window-opacity`.
    SetWindowBlur {
        state: BlurState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Keep a window out of screen captures, or let it back in (`toggle` by default). While it
    /// is on, every capture has opaque black where the window, its popups and its dialogs are,
    /// and where the panel shows its preview or its application's notifications; the display is
    /// unchanged. It lasts until it is switched off or the window closes. With `app` it is every
    /// window of the window's application (those with its application id), the ones it opens
    /// later included, until it is switched off with `app` again.
    SetWindowNoScreencast {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        app: bool,
    },
    /// Keep a window above the windows that are not kept so, or let it back among them (`toggle`
    /// by default). A fullscreen window that covers its output covers it too. It lasts until it
    /// is switched off or the window closes.
    SetWindowAlwaysOnTop {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Put a window on every workspace of its output, or back on one (`toggle` by default): while
    /// it is on, the window goes along when its output shows another workspace. A fullscreen
    /// window stays where it is.
    SetWindowPinned {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Move a window to a workspace; with `follow` (the default) the workspace and the window are
    /// focused too.
    MoveWindowToWorkspace {
        workspace: WorkspaceRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default = "yes")]
        follow: bool,
    },
    /// Snap a window to a part of its output, as dragging it to an edge does: `"left"` and
    /// `"right"` halves (from the other half: back where it was; from its own half: to the next
    /// output over), `"up"` (maximize, or the top quarter of a half), `"down"` (back where it
    /// was, or the bottom quarter of a half), a zone by name, or `"restore"`.
    SnapWindow {
        target: SnapTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
    },
    /// Move a window to an output's active workspace.
    MoveWindowToOutput {
        output: OutputRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<WindowId>,
        #[serde(default = "yes")]
        follow: bool,
    },

    // Workspaces.
    /// Show a workspace on `output` (default: the focused output).
    FocusWorkspace {
        workspace: WorkspaceRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<OutputRef>,
    },
    /// Show or hide a special workspace over an output.
    ToggleSpecialWorkspace {
        #[serde(default = "default_special")]
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<OutputRef>,
    },
    /// Name a numbered workspace; `null` or `""` clears the name.
    RenameWorkspace {
        #[serde(deserialize_with = "nullable")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceRef>,
    },
    MoveWorkspaceToOutput {
        output: OutputRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<WorkspaceRef>,
    },

    // Outputs and keyboard.
    /// Make an output the focused output.
    FocusOutput {
        output: OutputRef,
        #[serde(default = "yes")]
        warp_pointer: bool,
    },
    /// DPMS: `"*"` (the default) is every output; `"toggle"` turns every output on if any is off,
    /// else every one off.
    SetOutputPower {
        state: Toggle,
        #[serde(default = "all_outputs")]
        output: OutputRef,
    },
    ConfigureOutput(Box<ConfigureOutput>),
    /// Toggle HDR on an output until the next config reload; `"*"` is the output under the
    /// pointer.
    ToggleHdr {
        output: OutputRef,
    },
    /// Hold or release an idle inhibitor (one per IPC connection; binds share one).
    InhibitIdle {
        #[serde(default)]
        state: Toggle,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    SwitchKeyboardLayout {
        layout: LayoutRef,
    },
    /// Toggle the focused surface's keyboard-shortcuts inhibitor.
    ToggleShortcutsInhibit {},

    // Synthetic input (IPC only).
    /// Warp the pointer to a global logical position.
    PointerMove {
        x: f64,
        y: f64,
    },
    PointerMoveRelative {
        dx: f64,
        dy: f64,
    },
    PointerButton {
        #[serde(default)]
        button: Button,
        #[serde(default = "click")]
        state: ButtonState,
    },
    /// Scroll: with `discrete`, `dy` is in notches (1.0 = one notch down), else logical pixels.
    PointerScroll {
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
        #[serde(default = "yes")]
        discrete: bool,
        #[serde(default = "wheel")]
        source: ScrollSource,
    },
    /// A key through the seat with the current keymap: `key` (a chord or keysym name) or `code`
    /// (evdev), exactly one of them.
    Key {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<u32>,
        #[serde(default = "tap")]
        state: KeyState,
        /// Let the key filter match `[binds]` and shortcuts.
        #[serde(default)]
        binds: bool,
    },
    /// Chords typed by the typist with its own keymap.
    SendKeys {
        keys: KeySeq,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u32>,
    },
    /// Text typed by the typist (at most 4096 bytes).
    Type {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<WindowId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay_ms: Option<u32>,
    },
    /// Release every key and button this connection holds.
    ReleaseInput {},

    // Capture.
    Screenshot(ScreenshotAction),
    /// End every screen capture.
    StopSharing {},
    StopCapture {
        session: u64,
    },

    // Pointer binds only (contract A34).
    /// Move the window under the pointer while the bind's button is held.
    MoveWindowInteractive {},
    /// Resize the window under the pointer from the edges of its quarter under the pointer.
    ResizeWindowInteractive {},

    // The native panel (S2 contract A5): with the panel off they answer `unsupported`.
    /// Lock the session with the panel's lock screen.
    Lock {},
    /// Open a popup of the panel on `output`, or close it if it is the one open there.
    PanelToggle {
        popup: PanelPopupName,
        #[serde(default = "focused_output")]
        output: OutputRef,
    },
    /// Change the default sink's (or source's) volume.
    Volume {
        change: VolumeChange,
        #[serde(default)]
        target: AudioTarget,
    },
    /// Mute or unmute the default sink (or source).
    ToggleMute {
        #[serde(default)]
        target: AudioTarget,
    },
    /// Ask the preferred media player to play, pause or skip.
    Media {
        command: MediaCommand,
    },
    /// Change the brightness of the backlight (a laptop's built-in screen), in percent points
    /// of its range, through logind.
    Brightness {
        change: VolumeChange,
    },
    /// Turn the night light on or off whatever its schedule says, until the schedule says the
    /// same again.
    NightLight {
        #[serde(default)]
        state: Toggle,
    },
    /// Magnify an output, or show it as it is again: what the display shows is larger, and the
    /// part shown follows the pointer. The output the pointer is on unless one is named.
    Zoom {
        change: ZoomChange,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<OutputName>,
    },
}

fn kill() -> Signal {
    Signal::Kill
}

fn click() -> ButtonState {
    ButtonState::Click
}

fn wheel() -> ScrollSource {
    ScrollSource::Wheel
}

fn tap() -> KeyState {
    KeyState::Tap
}

impl Action {
    /// The `exit` action.
    pub const EXIT: Action = Action::Exit {};

    /// Every canonical action name, in catalogue order.
    pub const NAMES: &'static [&'static str] = &[
        "exit",
        "vt",
        "reload-config",
        "spawn",
        "emit-event",
        "focus-window",
        "focus-window-direction",
        "focus-window-previous",
        "cycle-window",
        "switch-window",
        "close-window",
        "kill-window",
        "move-window",
        "resize-window",
        "set-window-geometry",
        "centre-window",
        "maximize-window",
        "toggle-maximize",
        "fullscreen-window",
        "toggle-fullscreen",
        "minimize-window",
        "restore-window",
        "raise-window",
        "lower-window",
        "set-window-urgent",
        "tag-window",
        "set-window-opacity",
        "set-window-blur",
        "set-window-no-screencast",
        "set-window-always-on-top",
        "set-window-pinned",
        "move-window-to-workspace",
        "move-window-to-output",
        "focus-workspace",
        "toggle-special-workspace",
        "rename-workspace",
        "move-workspace-to-output",
        "focus-output",
        "set-output-power",
        "configure-output",
        "toggle-hdr",
        "inhibit-idle",
        "switch-keyboard-layout",
        "toggle-shortcuts-inhibit",
        "pointer-move",
        "pointer-move-relative",
        "pointer-button",
        "pointer-scroll",
        "key",
        "send-keys",
        "type",
        "release-input",
        "screenshot",
        "stop-sharing",
        "stop-capture",
        "move-window-interactive",
        "resize-window-interactive",
        "lock",
        "panel-toggle",
        "volume",
        "toggle-mute",
        "media",
        "brightness",
        "snap-window",
        "night-light",
        "zoom",
    ];

    /// The only alias: the American spelling of `centre-window`.
    pub const ALIASES: &'static [(&'static str, &'static str)] = &[("center-window", "centre-window")];

    /// `{ spawn = … }`.
    pub fn spawn(command: Command) -> Action {
        Action::Spawn {
            command,
            cwd: None,
            env: None,
        }
    }

    /// `{ vt = … }`.
    pub fn vt(vt: i32) -> Action {
        Action::Vt { vt }
    }

    /// `{ toggle-hdr = … }`.
    pub fn toggle_hdr(output: OutputRef) -> Action {
        Action::ToggleHdr { output }
    }

    /// The canonical name (`"focus-workspace"`).
    pub fn name(&self) -> &'static str {
        match self {
            Action::Exit {} => "exit",
            Action::Vt { .. } => "vt",
            Action::ReloadConfig {} => "reload-config",
            Action::Spawn { .. } => "spawn",
            Action::EmitEvent { .. } => "emit-event",
            Action::FocusWindow { .. } => "focus-window",
            Action::FocusWindowDirection { .. } => "focus-window-direction",
            Action::FocusWindowPrevious {} => "focus-window-previous",
            Action::CycleWindow {} => "cycle-window",
            Action::SwitchWindow { .. } => "switch-window",
            Action::CloseWindow { .. } => "close-window",
            Action::KillWindow { .. } => "kill-window",
            Action::MoveWindow { .. } => "move-window",
            Action::ResizeWindow { .. } => "resize-window",
            Action::SetWindowGeometry { .. } => "set-window-geometry",
            Action::CentreWindow { .. } => "centre-window",
            Action::MaximizeWindow { .. } => "maximize-window",
            Action::ToggleMaximize {} => "toggle-maximize",
            Action::FullscreenWindow { .. } => "fullscreen-window",
            Action::ToggleFullscreen {} => "toggle-fullscreen",
            Action::MinimizeWindow { .. } => "minimize-window",
            Action::RestoreWindow { .. } => "restore-window",
            Action::RaiseWindow { .. } => "raise-window",
            Action::LowerWindow { .. } => "lower-window",
            Action::SetWindowUrgent { .. } => "set-window-urgent",
            Action::TagWindow { .. } => "tag-window",
            Action::SetWindowOpacity { .. } => "set-window-opacity",
            Action::SetWindowBlur { .. } => "set-window-blur",
            Action::SetWindowNoScreencast { .. } => "set-window-no-screencast",
            Action::SetWindowAlwaysOnTop { .. } => "set-window-always-on-top",
            Action::SetWindowPinned { .. } => "set-window-pinned",
            Action::MoveWindowToWorkspace { .. } => "move-window-to-workspace",
            Action::MoveWindowToOutput { .. } => "move-window-to-output",
            Action::FocusWorkspace { .. } => "focus-workspace",
            Action::ToggleSpecialWorkspace { .. } => "toggle-special-workspace",
            Action::RenameWorkspace { .. } => "rename-workspace",
            Action::MoveWorkspaceToOutput { .. } => "move-workspace-to-output",
            Action::FocusOutput { .. } => "focus-output",
            Action::SetOutputPower { .. } => "set-output-power",
            Action::ConfigureOutput(_) => "configure-output",
            Action::ToggleHdr { .. } => "toggle-hdr",
            Action::InhibitIdle { .. } => "inhibit-idle",
            Action::SwitchKeyboardLayout { .. } => "switch-keyboard-layout",
            Action::ToggleShortcutsInhibit {} => "toggle-shortcuts-inhibit",
            Action::PointerMove { .. } => "pointer-move",
            Action::PointerMoveRelative { .. } => "pointer-move-relative",
            Action::PointerButton { .. } => "pointer-button",
            Action::PointerScroll { .. } => "pointer-scroll",
            Action::Key { .. } => "key",
            Action::SendKeys { .. } => "send-keys",
            Action::Type { .. } => "type",
            Action::ReleaseInput {} => "release-input",
            Action::Screenshot(_) => "screenshot",
            Action::StopSharing {} => "stop-sharing",
            Action::StopCapture { .. } => "stop-capture",
            Action::MoveWindowInteractive {} => "move-window-interactive",
            Action::ResizeWindowInteractive {} => "resize-window-interactive",
            Action::Lock {} => "lock",
            Action::PanelToggle { .. } => "panel-toggle",
            Action::Volume { .. } => "volume",
            Action::ToggleMute { .. } => "toggle-mute",
            Action::Media { .. } => "media",
            Action::Brightness { .. } => "brightness",
            Action::SnapWindow { .. } => "snap-window",
            Action::NightLight { .. } => "night-light",
            Action::Zoom { .. } => "zoom",
        }
    }

    /// The field a non-table value fills (`{ focus-workspace = 3 }`), by canonical action name;
    /// `None` for actions without one (and for unknown names).
    pub fn primary_field(name: &str) -> Option<&'static str> {
        Some(match name {
            "vt" => "vt",
            "spawn" => "command",
            "emit-event" => "name",
            "focus-window"
            | "close-window"
            | "kill-window"
            | "move-window"
            | "resize-window"
            | "set-window-geometry"
            | "centre-window"
            | "center-window"
            | "restore-window"
            | "raise-window"
            | "lower-window" => "id",
            "focus-window-direction" | "switch-window" => "direction",
            "maximize-window" | "fullscreen-window" | "minimize-window" | "set-window-urgent" | "set-output-power"
            | "inhibit-idle" | "night-light" => "state",
            "tag-window" => "tag",
            "set-window-opacity" => "opacity",
            "set-window-blur" | "set-window-no-screencast" | "set-window-always-on-top" | "set-window-pinned" => "state",
            "move-window-to-workspace" | "focus-workspace" => "workspace",
            "move-window-to-output" | "move-workspace-to-output" | "focus-output" | "toggle-hdr" => "output",
            "toggle-special-workspace" | "rename-workspace" => "name",
            "switch-keyboard-layout" => "layout",
            "pointer-button" => "button",
            "key" => "key",
            "send-keys" => "keys",
            "type" => "text",
            "screenshot" => "target",
            "stop-capture" => "session",
            "panel-toggle" => "popup",
            "volume" => "change",
            "toggle-mute" => "target",
            "media" => "command",
            "brightness" => "change",
            "zoom" => "change",
            "snap-window" => "target",
            _ => return None,
        })
    }

    /// The capability class an IPC peer needs to run it (02 §9.4, 00 §1.4). Binds run with every
    /// class.
    pub fn class(&self) -> Class {
        match self {
            Action::Exit {} | Action::Vt { .. } | Action::Lock {} => Class::Session,
            Action::ReloadConfig {} | Action::Spawn { .. } => Class::Exec,
            Action::EmitEvent { .. }
            | Action::FocusWindow { .. }
            | Action::FocusWindowDirection { .. }
            | Action::FocusWindowPrevious {}
            | Action::CycleWindow {}
            | Action::SwitchWindow { .. }
            | Action::CloseWindow { .. }
            | Action::KillWindow { .. }
            | Action::MoveWindow { .. }
            | Action::ResizeWindow { .. }
            | Action::SetWindowGeometry { .. }
            | Action::CentreWindow { .. }
            | Action::MaximizeWindow { .. }
            | Action::ToggleMaximize {}
            | Action::FullscreenWindow { .. }
            | Action::ToggleFullscreen {}
            | Action::MinimizeWindow { .. }
            | Action::RestoreWindow { .. }
            | Action::RaiseWindow { .. }
            | Action::LowerWindow { .. }
            | Action::SetWindowUrgent { .. }
            | Action::TagWindow { .. }
            | Action::SetWindowOpacity { .. }
            | Action::SetWindowBlur { .. }
            | Action::SetWindowAlwaysOnTop { .. }
            | Action::SetWindowPinned { .. }
            | Action::MoveWindowToWorkspace { .. }
            | Action::MoveWindowToOutput { .. }
            | Action::SnapWindow { .. }
            | Action::FocusWorkspace { .. }
            | Action::ToggleSpecialWorkspace { .. }
            | Action::RenameWorkspace { .. }
            | Action::MoveWorkspaceToOutput { .. }
            | Action::SwitchKeyboardLayout { .. }
            | Action::ToggleShortcutsInhibit {}
            | Action::MoveWindowInteractive {}
            | Action::ResizeWindowInteractive {}
            | Action::PanelToggle { .. }
            | Action::Volume { .. }
            | Action::ToggleMute { .. }
            | Action::Media { .. } => Class::Window,
            Action::FocusOutput { .. }
            | Action::SetOutputPower { .. }
            | Action::ConfigureOutput(_)
            | Action::ToggleHdr { .. }
            | Action::InhibitIdle { .. }
            | Action::Brightness { .. }
            | Action::NightLight { .. }
            | Action::Zoom { .. } => Class::Output,
            Action::PointerMove { .. }
            | Action::PointerMoveRelative { .. }
            | Action::PointerButton { .. }
            | Action::PointerScroll { .. }
            | Action::Key { .. }
            | Action::SendKeys { .. }
            | Action::Type { .. }
            | Action::ReleaseInput {} => Class::Input,
            // What a capture shows of a window: lifting it uncovers the window's pixels.
            Action::Screenshot(_)
            | Action::StopSharing {}
            | Action::StopCapture { .. }
            | Action::SetWindowNoScreencast { .. } => Class::Capture,
        }
    }

    /// A `[binds]` entry may use it: false exactly for the synthetic-input actions, which are IPC
    /// only (contract A1). A bind using one is a config error with its line and column.
    pub fn bindable(&self) -> bool {
        self.class() != Class::Input
    }

    /// Only a pointer bind (`Super+MouseLeft`) may run it (contract A34): true exactly for
    /// `move-window-interactive` and `resize-window-interactive`. On a key chord they are a
    /// config error; the IPC answers them with `invalid-params`.
    pub fn pointer_only(&self) -> bool {
        matches!(
            self,
            Action::MoveWindowInteractive {} | Action::ResizeWindowInteractive {}
        )
    }

    /// Parses an action written in any of the three forms (the rules of the module docs).
    pub fn from_value(value: Value) -> Result<Action, String> {
        let action = Action::deserialize(normalise(value)?).map_err(|err| err.to_string())?;
        action.check()?;
        Ok(action)
    }

    /// The canonical form, `{"name":{fields}}`.
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("actions always serialise")
    }

    /// Rules a field's type cannot express. They are errors of the written action, so the config
    /// reports them with a line and column and the IPC as `invalid-params`.
    fn check(&self) -> Result<(), String> {
        match self {
            Action::EmitEvent { name, .. } => {
                let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-');
                if name.is_empty() || name.len() > 64 || !name.bytes().all(valid) {
                    return Err(format!(
                        "event name `{name}` must be 1–64 characters of a-z, 0-9, `.`, `_`, `-`"
                    ));
                }
            }
            Action::FocusWindow {
                id: None,
                app_id: None,
                title: None,
                ..
            } => {
                return Err("focus-window needs `id`, `app_id` or `title`".into());
            }
            Action::SetWindowOpacity {
                opacity: OpacityArg::Set(opacity),
                ..
            } if !(OpacityArg::MIN..=1.0).contains(opacity) => {
                return Err(format!("opacity {opacity} is outside 0.1 ..= 1.0"));
            }
            Action::Key { key, code, .. } if key.is_some() == code.is_some() => {
                return Err("key needs exactly one of `key` and `code`".into());
            }
            Action::Screenshot(spec) if spec.edit && !spec.target.editable() => {
                return Err(
                    "screenshot `edit` goes with the targets focused-output, focused-window and all-outputs only"
                        .into(),
                );
            }
            _ => {}
        }
        Ok(())
    }
}

/// The canonical name of `name`, or the error for an unknown one.
fn canonical_name(name: &str) -> Result<&'static str, String> {
    if let Some(&(_, canonical)) = Action::ALIASES.iter().find(|(alias, _)| *alias == name) {
        return Ok(canonical);
    }
    Action::NAMES
        .iter()
        .copied()
        .find(|known| *known == name)
        .ok_or_else(|| format!("unknown action `{name}`"))
}

/// Brings the three written forms to the canonical `{"name":{fields}}`.
fn normalise(value: Value) -> Result<Value, String> {
    let (name, inner) = match value {
        Value::String(name) => (canonical_name(&name)?, Value::Object(Map::new())),
        Value::Object(map) => {
            if map.len() != 1 {
                let keys: Vec<String> = map.keys().map(|key| format!("`{key}`")).collect();
                return Err(format!(
                    "an action is a table with exactly one key, the action's name; found {}",
                    if keys.is_empty() {
                        "none".to_owned()
                    } else {
                        keys.join(", ")
                    }
                ));
            }
            let (name, inner) = map.into_iter().next().expect("one entry");
            let name = canonical_name(&name)?;
            let inner = match inner {
                Value::Object(_) => inner,
                scalar => match Action::primary_field(name) {
                    Some(field) => {
                        let mut fields = Map::new();
                        fields.insert(field.to_owned(), scalar);
                        Value::Object(fields)
                    }
                    None => {
                        return Err(format!(
                            "`{name}` takes no value; write \"{name}\" or {{ {name} = {{ … }} }}"
                        ));
                    }
                },
            };
            (name, inner)
        }
        other => {
            return Err(format!(
                "expected an action (a name or a table with one key), found {other}"
            ));
        }
    };
    let mut canonical = Map::new();
    canonical.insert(name.to_owned(), inner);
    Ok(Value::Object(canonical))
}

impl Serialize for Action {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Action::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Action {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Action, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Action::from_value(value).map_err(de::Error::custom)
    }
}

impl FromStr for Action {
    type Err = String;
    /// An action as JSON (`{"focus-workspace":3}`), or a bare name (`close-window`).
    fn from_str(s: &str) -> Result<Action, String> {
        let value = serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.to_owned()));
        Action::from_value(value)
    }
}

impl fmt::Display for Action {
    /// The canonical JSON form.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| fmt::Error)?)
    }
}

/// What an action answers (02 §9.8): the objects it acted on. `None` fields are left out on the
/// wire.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputName>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<OutputName>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The new layout index (`switch-keyboard-layout`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<u32>,
    /// The config's state after `reload-config`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<ConfigInfo>,
    /// How many captures `stop-sharing` or `stop-capture` ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<ScreenshotInfo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_references_parse_and_print_canonically() {
        let cases: &[(&str, WorkspaceRef, &str)] = &[
            ("3", WorkspaceRef::Number(3), "3"),
            ("9999", WorkspaceRef::Number(9999), "9999"),
            ("name:web", WorkspaceRef::Name("web".into()), "name:web"),
            ("special", WorkspaceRef::Special("special".into()), "special:special"),
            ("special:magic", WorkspaceRef::Special("magic".into()), "special:magic"),
            (
                "+1",
                WorkspaceRef::Relative {
                    delta: 1,
                    scope: RelScope::Output,
                },
                "+1",
            ),
            (
                "-2",
                WorkspaceRef::Relative {
                    delta: -2,
                    scope: RelScope::Output,
                },
                "-2",
            ),
            (
                "e+1",
                WorkspaceRef::Relative {
                    delta: 1,
                    scope: RelScope::Any,
                },
                "e+1",
            ),
            (
                "e-1",
                WorkspaceRef::Relative {
                    delta: -1,
                    scope: RelScope::Any,
                },
                "e-1",
            ),
            (
                "r+2",
                WorkspaceRef::Relative {
                    delta: 2,
                    scope: RelScope::Numbers,
                },
                "r+2",
            ),
            (
                "r-1",
                WorkspaceRef::Relative {
                    delta: -1,
                    scope: RelScope::Numbers,
                },
                "r-1",
            ),
            ("previous", WorkspaceRef::Previous, "previous"),
            ("empty", WorkspaceRef::Empty, "empty"),
        ];
        for (text, expected, canonical) in cases {
            let parsed: WorkspaceRef = text.parse().unwrap();
            assert_eq!(&parsed, expected, "{text}");
            assert_eq!(parsed.to_string(), *canonical);
            assert_eq!(canonical.parse::<WorkspaceRef>().unwrap(), parsed);
        }
        for bad in [
            "", "0", "10000", "id:3", "name:", "special:", "+0", "e", "r", "+x", "prev", "-", "3a",
        ] {
            assert!(bad.parse::<WorkspaceRef>().is_err(), "{bad}");
        }
        assert_eq!(
            serde_json::from_str::<WorkspaceRef>("3").unwrap(),
            WorkspaceRef::Number(3)
        );
        assert!(serde_json::from_str::<WorkspaceRef>("0").is_err());
        assert!(serde_json::from_str::<WorkspaceRef>("-1").is_err());
        assert_eq!(serde_json::to_string(&WorkspaceRef::Number(3)).unwrap(), "3");
        assert_eq!(
            serde_json::to_string(&WorkspaceRef::Special("m".into())).unwrap(),
            "\"special:m\""
        );
    }

    #[test]
    fn output_references_parse() {
        let cases: &[(&str, OutputRef)] = &[
            ("DP-1", OutputRef::Name("DP-1".into())),
            ("focused", OutputRef::Focused),
            ("*", OutputRef::All),
            ("left", OutputRef::Direction(Direction::Left)),
            ("right", OutputRef::Direction(Direction::Right)),
            ("up", OutputRef::Direction(Direction::Up)),
            ("down", OutputRef::Direction(Direction::Down)),
            ("next", OutputRef::Next),
            ("previous", OutputRef::Previous),
        ];
        for (text, expected) in cases {
            let parsed: OutputRef = text.parse().unwrap();
            assert_eq!(&parsed, expected);
            assert_eq!(parsed.to_string(), *text);
        }
        assert!("".parse::<OutputRef>().is_err());
        assert!(serde_json::from_str::<OutputRef>("1").is_err());
    }

    #[test]
    fn argument_types_parse() {
        assert_eq!("800".parse::<Dimension>().unwrap(), Dimension::Absolute(800));
        assert_eq!("+50".parse::<Dimension>().unwrap(), Dimension::Relative(50));
        assert_eq!("-50".parse::<Dimension>().unwrap(), Dimension::Relative(-50));
        assert_eq!("50%".parse::<Dimension>().unwrap(), Dimension::Percent(50.0));
        for bad in ["", "x", "0%", "101%", "50 %", "%"] {
            assert!(bad.parse::<Dimension>().is_err(), "{bad}");
        }
        assert_eq!(
            serde_json::from_str::<Dimension>("800").unwrap(),
            Dimension::Absolute(800)
        );
        assert_eq!(serde_json::to_string(&Dimension::Relative(-5)).unwrap(), "\"-5\"");
        assert_eq!(serde_json::to_string(&Dimension::Percent(12.5)).unwrap(), "\"12.5%\"");

        for (text, toggle) in [("on", Toggle::On), ("off", Toggle::Off), ("toggle", Toggle::Toggle)] {
            assert_eq!(text.parse::<Toggle>().unwrap(), toggle);
        }
        assert_eq!(serde_json::from_str::<Toggle>("true").unwrap(), Toggle::On);
        assert_eq!(serde_json::from_str::<Toggle>("false").unwrap(), Toggle::Off);
        assert!(serde_json::from_str::<Toggle>("\"maybe\"").is_err());
        assert!(Toggle::Toggle.apply(false) && !Toggle::Off.apply(true));

        assert_eq!("next".parse::<LayoutRef>().unwrap(), LayoutRef::Next);
        assert_eq!("prev".parse::<LayoutRef>().unwrap(), LayoutRef::Prev);
        assert_eq!("2".parse::<LayoutRef>().unwrap(), LayoutRef::Index(2));
        assert_eq!("se".parse::<LayoutRef>().unwrap(), LayoutRef::Name("se".into()));
        assert_eq!(serde_json::from_str::<LayoutRef>("1").unwrap(), LayoutRef::Index(1));

        assert_eq!("back".parse::<Button>().unwrap().code(), 0x113);
        assert_eq!("forward".parse::<Button>().unwrap().code(), 0x114);
        assert_eq!("274".parse::<Button>().unwrap(), Button::Code(274));
        assert_eq!(serde_json::from_str::<Button>("275").unwrap(), Button::Code(275));
        assert!("wheel".parse::<Button>().is_err());

        assert_eq!("usr1".parse::<Signal>().unwrap(), Signal::Usr1);
        assert_eq!(Signal::ALL.len(), 9);
        assert!("sigkill".parse::<Signal>().is_err());
        assert_eq!("tap".parse::<KeyState>().unwrap(), KeyState::Tap);
        assert_eq!("click".parse::<ButtonState>().unwrap(), ButtonState::Click);
        assert_eq!("continuous".parse::<ScrollSource>().unwrap(), ScrollSource::Continuous);
        assert_eq!("up".parse::<Direction>().unwrap(), Direction::Up);

        assert_eq!("all-outputs".parse::<ShotTarget>().unwrap(), ShotTarget::AllOutputs);
        for bad in ["region", "output", "window", "all"] {
            assert!(bad.parse::<ShotTarget>().is_err(), "03's `{bad}` is not a target (A1)");
        }
    }

    #[test]
    fn the_panels_argument_types_parse() {
        for (text, change) in [
            ("+5", VolumeChange::Raise(5)),
            ("-100", VolumeChange::Lower(100)),
            ("0", VolumeChange::Set(0)),
            ("100", VolumeChange::Set(100)),
        ] {
            assert_eq!(text.parse::<VolumeChange>().unwrap(), change, "{text}");
            assert_eq!(change.to_string(), text);
            assert_eq!(serde_json::to_string(&change).unwrap(), format!("\"{text}\""));
        }
        for bad in [
            "", "+", "-", "+0", "-0", "+101", "101", "256", "5%", "+-5", " 5", "five",
        ] {
            assert!(bad.parse::<VolumeChange>().is_err(), "{bad}");
        }
        // Always a string: a bare number could be read as either a step or a level.
        assert!(serde_json::from_str::<VolumeChange>("5").is_err());

        for (text, change) in [
            ("+25", ZoomChange::In(25)),
            ("-100", ZoomChange::Out(100)),
            ("100", ZoomChange::Set(100)),
            ("3200", ZoomChange::Set(3200)),
        ] {
            assert_eq!(text.parse::<ZoomChange>().unwrap(), change, "{text}");
            assert_eq!(change.to_string(), text);
            assert_eq!(serde_json::to_string(&change).unwrap(), format!("\"{text}\""));
        }
        for bad in [
            "", "+", "-", "+0", "-0", "+101", "-101", "99", "0", "3201", "70000", "200%", "2x", " 200", "two",
        ] {
            assert!(bad.parse::<ZoomChange>().is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<ZoomChange>("200").is_err());

        assert_eq!(PanelPopupName::ALL.len(), 10);
        assert_eq!(
            "control-centre".parse::<PanelPopupName>().unwrap(),
            PanelPopupName::ControlCentre
        );
        assert!("control-center".parse::<PanelPopupName>().is_err());
        assert_eq!(AudioTarget::default(), AudioTarget::Output);
        assert_eq!("play-pause".parse::<MediaCommand>().unwrap(), MediaCommand::PlayPause);
        assert!("pause".parse::<MediaCommand>().is_err());
    }

    #[test]
    fn every_name_is_known_and_has_a_class() {
        for name in Action::NAMES {
            assert_eq!(canonical_name(name).unwrap(), *name);
        }
        assert_eq!(canonical_name("center-window").unwrap(), "centre-window");
        assert!(canonical_name("none").is_err());
    }
}
