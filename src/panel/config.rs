//! `[panel]` and its sub-tables: the native panel's settings (04 §1.2, contract A3 and §1.3).
//!
//! The table is [`crate::config::Config::panel`]; `[general] panel` switches the panel on, and
//! the panel's colours are `[decorations]` keys ([`crate::decor::DecorationsConfig`], A4). S1's
//! conventions hold (contract §1.3): every table is `#[serde(default, deny_unknown_fields)]`,
//! every check is a serde error, so a bad value fails the whole file with its line and column,
//! and every type serialises in the spelling it is read in (`config-get` and the JSON round trip
//! of `config.example.toml`). Values that need the system to be judged (a font that is not
//! installed, a wallpaper folder that does not exist, `qalc` missing) are not errors: the panel
//! falls back and `skarn --check-config` says so.
//!
//! Paths are [`ConfigPath`]s, expanded by Skarn with the screenshot path's expander
//! ([`crate::screenshot::config::pieces`]); the helpers only ever see absolute paths.

use std::{fmt, path::PathBuf};

use chrono::format::{Fixed, Item, Numeric, StrftimeItems};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use skarn_panel_proto::config as proto;
use tracing::{debug, info};

use crate::{
    config::Config,
    decor::DecorationsConfig,
    effects::PanelEffects,
    lock::LockConfig,
    screenshot::config::{pieces, PathEnv, Piece, Variables},
    state::Skarn,
};

/// A range check for one numeric key, as a `deserialize_with` function: the key's name is in the
/// message, since the error only carries the value's line and column. A NaN is outside every
/// range.
macro_rules! bounded {
    ($name:ident, $ty:ty, $key:literal, $min:expr, $max:expr) => {
        fn $name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<$ty, D::Error> {
            let value = <$ty>::deserialize(deserializer)?;
            if ($min..=$max).contains(&value) {
                Ok(value)
            } else {
                Err(de::Error::custom(format!(
                    concat!($key, " {} is outside {} ..= {}"),
                    value, $min, $max
                )))
            }
        }
    };
}

bounded!(height, u32, "height", 32, 96);
bounded!(margin, u32, "margin", 0, 64);
bounded!(bounded_radius, u32, "radius", 0, 64);
bounded!(reactive_duration, u32, "reactive_duration_ms", 0, 2000);
bounded!(autohide_delay, u32, "autohide_delay_ms", 0, 10_000);
bounded!(hot_zone, u32, "autohide_hot_zone_px", 1, 16);

/// `[panel] radius`: unset follows `[decorations] corner_radius`.
fn radius<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    Option::<u32>::deserialize(deserializer)?
        .map(|value| bounded_radius(serde::de::value::U32Deserializer::new(value)))
        .transpose()
}
bounded!(font_size, f32, "font_size", 8.0, 32.0);
bounded!(refresh_minutes, u32, "refresh_minutes", 5, 180);
bounded!(notification_history_size, u32, "history_size", 0, 1000);
bounded!(history_days, u32, "history_days", 0, 365);
bounded!(toast_min_seconds, f32, "toast_min_seconds", 1.0, 60.0);
bounded!(toast_max_seconds, f32, "toast_max_seconds", 1.0, 300.0);
bounded!(clipboard_history_size, u32, "history_size", 1, 1000);
bounded!(max_item_mib, u32, "max_item_mib", 1, 256);
bounded!(persist_max_mib, u32, "persist_max_mib", 0, 256);
bounded!(transition_ms, u32, "transition_ms", 0, 2000);
bounded!(max_volume, u32, "max_volume", 100, 150);
bounded!(step, u32, "step", 1, 25);

/// A key that is 0 ("off") or within `min ..= max`, as a `deserialize_with` function.
macro_rules! zero_or_bounded {
    ($name:ident, $key:literal, $min:expr, $max:expr) => {
        fn $name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
            let value = u32::deserialize(deserializer)?;
            if value == 0 || ($min..=$max).contains(&value) {
                Ok(value)
            } else {
                Err(de::Error::custom(format!(
                    concat!($key, " {} is neither 0 nor within {} ..= {}"),
                    value, $min, $max
                )))
            }
        }
    };
}

zero_or_bounded!(scan_seconds, "scan_seconds", 10, 120);
zero_or_bounded!(scan_timeout_seconds, "scan_timeout_seconds", 30, 3600);

/// `[panel]` (04 §1.2 with contract A3).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    /// Which edge of the output the bar is along: `"bottom"` (the default), `"top"`, `"left"` or
    /// `"right"`.
    pub position: PanelPosition,
    /// The bar's thickness in logical pixels, 32 ..= 96: its height along the top or the bottom
    /// edge, its width along the left or the right one. Out of range is an error, not clamped:
    /// the reserved zone follows it.
    #[serde(deserialize_with = "height")]
    pub height: u32,
    /// Whether the bar floats: a rounded card `margin` away from the output's edges, with the
    /// desktop around it. `false` is the docked strip along the whole edge.
    pub floating: bool,
    /// The gap between a floating bar and the output's edges (the one it is along and the two
    /// at its ends), in logical pixels, 0 ..= 64. The windows' zone is `height + margin`. Ignored
    /// while docked.
    #[serde(deserialize_with = "margin")]
    pub margin: u32,
    /// The corner radius of a floating bar in logical pixels, 0 ..= 64 (cut to half the height
    /// when drawn). Unset: `[decorations] corner_radius`. Ignored while docked.
    #[serde(deserialize_with = "radius")]
    pub radius: Option<u32>,
    /// When the bar shows: `"always"` (the default; reactive, see `reactive_maximized`),
    /// `"autohide"` (hidden until the pointer touches the bar's edge) or `"dodge"` (hidden while
    /// a window overlaps it). Hidden bars reserve no zone: windows use the whole output.
    pub visibility: PanelVisibility,
    /// Whether the bar stops floating and loses its rounding (margin and radius 0, flush with
    /// the output's edges) while a maximized window is on the output's shown workspace.
    pub reactive_maximized: bool,
    /// How long the bar takes to change shape and to slide in or out, in milliseconds,
    /// 0 ..= 2000 (0: at once).
    #[serde(deserialize_with = "reactive_duration")]
    pub reactive_duration_ms: u32,
    /// How long the pointer must have left the bar (and nothing in the panel be open) before an
    /// autohiding or dodging bar goes away again, in milliseconds, 0 ..= 10000.
    #[serde(deserialize_with = "autohide_delay")]
    pub autohide_delay_ms: u32,
    /// The depth of the strip along the bar's edge of the output that reveals a hidden bar, in
    /// logical pixels, 1 ..= 16.
    #[serde(deserialize_with = "hot_zone")]
    pub autohide_hot_zone_px: u32,
    /// The font family of the panel's text and Nerd Font glyphs (`""`: fontconfig's monospace).
    /// A family that is not installed is not an error: the panel falls back and logs once.
    pub font: String,
    /// The font size in logical pixels (10 pt at 96 dpi is 13.3), 8 ..= 32.
    #[serde(deserialize_with = "font_size")]
    pub font_size: f32,
    /// The outputs that get a bar: `"all"`, or a list of output names.
    pub outputs: PanelOutputs,
    /// The workspace pills next to the launcher.
    pub workspace_pills: bool,
    /// The bar clock's format (strftime).
    pub clock_format: ClockFormat,
    /// The clock tooltip's format.
    pub clock_tooltip_format: ClockFormat,
    /// The date in the control centre's clock.
    pub date_format: ClockFormat,
    /// The calendar's first column (its week numbers are ISO 8601's whatever this says).
    pub first_weekday: Weekday,
    /// skarn-auth registers as the session's polkit agent. Applies at the helper's next start.
    pub polkit_agent: bool,
    /// skarn-panel-helper runs under Landlock with `no_new_privs` (01 §9.3). Applies at the
    /// helper's next start.
    pub sandbox: bool,
    pub launcher: LauncherConfig,
    #[serde(deserialize_with = "WeatherConfig::checked")]
    pub weather: WeatherConfig,
    #[serde(deserialize_with = "NotificationsConfig::checked")]
    pub notifications: NotificationsConfig,
    pub clipboard: ClipboardConfig,
    pub wallpaper: WallpaperConfig,
    pub mixer: MixerConfig,
    pub tray: TrayConfig,
    pub network: NetworkConfig,
    pub bluetooth: BluetoothConfig,
    pub system_monitor: SystemMonitorConfig,
    /// `[panel.effects.<kind|group>]`: opacity and blur per panel surface kind, under
    /// `[[panel_rule]]` (effects contract §2.7). A table of the lock screen may not switch blur on.
    #[serde(deserialize_with = "effects_checked")]
    pub effects: PanelEffects,
}

/// `[panel.effects]` with the check that needs several keys (the lock screen takes no blur), as a
/// `deserialize_with` of the table: the error points at it.
fn effects_checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<PanelEffects, D::Error> {
    let effects = PanelEffects::deserialize(deserializer)?;
    effects.check().map_err(de::Error::custom)?;
    Ok(effects)
}

impl Default for PanelConfig {
    fn default() -> Self {
        PanelConfig {
            position: PanelPosition::Bottom,
            height: 46,
            floating: true,
            margin: 8,
            radius: None,
            visibility: PanelVisibility::Always,
            reactive_maximized: true,
            reactive_duration_ms: 180,
            autohide_delay_ms: 400,
            autohide_hot_zone_px: 2,
            font: "JetBrainsMono Nerd Font".into(),
            font_size: 13.0,
            outputs: PanelOutputs::All,
            workspace_pills: true,
            clock_format: ClockFormat("%H:%M".into()),
            clock_tooltip_format: ClockFormat("%H:%M:%S".into()),
            date_format: ClockFormat("%d/%m/%Y".into()),
            first_weekday: Weekday::Monday,
            polkit_agent: true,
            sandbox: true,
            launcher: LauncherConfig::default(),
            weather: WeatherConfig::default(),
            notifications: NotificationsConfig::default(),
            clipboard: ClipboardConfig::default(),
            wallpaper: WallpaperConfig::default(),
            mixer: MixerConfig::default(),
            tray: TrayConfig::default(),
            network: NetworkConfig::default(),
            bluetooth: BluetoothConfig::default(),
            system_monitor: SystemMonitorConfig::default(),
            effects: PanelEffects::default(),
        }
    }
}

impl PanelConfig {
    /// `skarn --check-config`'s lines for `[panel]` and its sub-tables (04 §1.7), in the file's
    /// order, without the indent. `enabled` is `[general] panel`: with the panel off the first
    /// line says so and the keys are listed all the same, so a config can be checked before it
    /// is switched on. Paths are shown expanded with `env`. The checks against the system (the
    /// font, `qalc`, the folder, the helpers) are `--check-config`'s annotations (CFG.4).
    pub fn describe(&self, enabled: bool, env: &PathEnv) -> Vec<String> {
        let off = if enabled {
            ""
        } else {
            "off (the [panel] keys apply when panel = true) "
        };
        let launcher = &self.launcher;
        let weather = &self.weather;
        let notifications = &self.notifications;
        let clipboard = &self.clipboard;
        let wallpaper = &self.wallpaper;
        let coordinate = |value: Option<f64>| value.map_or_else(|| "unset".to_owned(), |value| value.to_string());
        let place = match (weather.place.is_empty(), weather.coordinates(), weather.ip_location) {
            (false, _, _) => format!("{:?}", weather.place),
            (true, Some(_), _) => "(coordinates)".to_owned(),
            (true, None, true) => "(IP lookup)".to_owned(),
            (true, None, false) => "(none)".to_owned(),
        };
        vec![
            format!(
                "panel: {off}position={} height={} floating={} margin={} radius={} visibility={} reactive_maximized={} \
                 reactive_duration_ms={} autohide_delay_ms={} autohide_hot_zone_px={} font={:?} font_size={} outputs={} workspace_pills={} \
                 clock_format={:?} clock_tooltip_format={:?} date_format={:?} first_weekday={} polkit_agent={} \
                 sandbox={}",
                self.position.as_str(),
                self.height,
                self.floating,
                self.margin,
                self.radius.map_or_else(|| "decorations".to_owned(), |radius| radius.to_string()),
                self.visibility.as_str(),
                self.reactive_maximized,
                self.reactive_duration_ms,
                self.autohide_delay_ms,
                self.autohide_hot_zone_px,
                self.font,
                self.font_size,
                self.outputs,
                self.workspace_pills,
                self.clock_format.as_str(),
                self.clock_tooltip_format.as_str(),
                self.date_format.as_str(),
                self.first_weekday.as_str(),
                self.polkit_agent,
                self.sandbox
            ),
            format!(
                "panel.launcher: search_url={:?} favourites_file={} terminal={} calculator={} currency_rates={}",
                launcher.search_url.as_str(),
                launcher.favourites_path(env).display(),
                launcher.terminal,
                launcher.calculator.as_str(),
                launcher.currency_rates
            ),
            format!(
                "panel.weather: enable={} place={place} latitude={} longitude={} units={} refresh_minutes={} \
                 ip_location={}",
                weather.enable,
                coordinate(weather.latitude),
                coordinate(weather.longitude),
                weather.units.as_str(),
                weather.refresh_minutes,
                weather.ip_location
            ),
            format!(
                "panel.notifications: enable={} history_size={} history_days={} toast_min_seconds={} \
                 toast_max_seconds={} honour_app_timeout={} critical_in_dnd={}",
                notifications.enable,
                notifications.history_size,
                notifications.history_days,
                notifications.toast_min_seconds,
                notifications.toast_max_seconds,
                notifications.honour_app_timeout,
                notifications.critical_in_dnd
            ),
            format!(
                "panel.clipboard: enable={} persist={} history_size={} max_item_mib={} ignore_apps={:?} \
                 record_sandboxed={} persist_max_mib={} persist_primary={}",
                clipboard.enable,
                clipboard.persist,
                clipboard.history_size,
                clipboard.max_item_mib,
                clipboard.ignore_apps,
                clipboard.record_sandboxed,
                clipboard.persist_max_mib,
                clipboard.persist_primary
            ),
            format!(
                "panel.wallpaper: enable={} folder={} fill={} transition_ms={}",
                wallpaper.enable,
                wallpaper.folder.expand(env).display(),
                wallpaper.fill.as_str(),
                wallpaper.transition_ms
            ),
            format!(
                "panel.mixer: max_volume={} step={}",
                self.mixer.max_volume, self.mixer.step
            ),
            format!("panel.tray: enable={}", self.tray.enable),
            format!(
                "panel.network: enable={} show_in_bar={} scan_seconds={} agent={} settings_command={:?}",
                self.network.enable,
                self.network.show_in_bar.as_str(),
                self.network.scan_seconds,
                self.network.agent,
                self.network.settings_command.as_str()
            ),
            format!(
                "panel.bluetooth: enable={} show_in_bar={} agent={} scan_timeout_seconds={} hide_unnamed={} settings_command={:?}",
                self.bluetooth.enable,
                self.bluetooth.show_in_bar.as_str(),
                self.bluetooth.agent,
                self.bluetooth.scan_timeout_seconds,
                self.bluetooth.hide_unnamed,
                self.bluetooth.settings_command.as_str()
            ),
            format!("panel.system_monitor: gpu={}", self.system_monitor.gpu.as_str()),
        ]
    }

    /// What skarn-panel-helper is told (04 §1.8, contract A6): the helper-facing keys of
    /// `[panel]`, `[lock] lock_on_sleep`/`lock_on_logind_request` and `[decorations] icon_theme`,
    /// expanded with `env` and switched-off services as `None`. Sent in the helper's `Hello` and
    /// again whenever it changes ([`PanelConfigDiff::helper`]).
    pub fn helper_config(
        &self,
        lock: &LockConfig,
        decorations: &DecorationsConfig,
        env: &PathEnv,
    ) -> proto::PanelHelperConfig {
        let weather = &self.weather;
        let notifications = &self.notifications;
        let clipboard = &self.clipboard;
        let place = weather.place.trim();
        proto::PanelHelperConfig {
            favourites_file: self.launcher.favourites_path(env),
            calculator: self.launcher.calculator.into(),
            currency_rates: self.launcher.currency_rates,
            weather: weather.enable.then(|| proto::WeatherSettings {
                place: (!place.is_empty()).then(|| place.to_owned()),
                coordinates: weather.coordinates(),
                units: weather.units.into(),
                refresh_minutes: weather.refresh_minutes,
                ip_location: weather.ip_location,
            }),
            notifications: notifications.enable.then_some(proto::NotificationSettings {
                history_size: notifications.history_size,
                history_days: notifications.history_days,
            }),
            clipboard: clipboard.enable.then_some(proto::ClipboardSettings {
                history_size: clipboard.history_size,
                max_item_bytes: u64::from(clipboard.max_item_mib) << 20,
                persist: clipboard.persist,
                record_sandboxed: clipboard.record_sandboxed,
            }),
            wallpaper_folder: self.wallpaper.folder.expand(env),
            tray: self.tray.enable,
            gpu: self.system_monitor.gpu.into(),
            sandbox: self.sandbox,
            // `""` as written: the helper finds the desktop's theme as the titlebars do.
            icon_theme: decorations.icon_theme.trim().to_owned(),
            lock_on_sleep: lock.lock_on_sleep,
            lock_on_logind_request: lock.lock_on_logind_request,
            network: self.network.enable.then_some(proto::NetworkSettings {
                scan_seconds: self.network.scan_seconds,
                agent: self.network.agent,
            }),
            bluetooth: self.bluetooth.enable.then_some(proto::BluetoothSettings {
                agent: self.bluetooth.agent,
                scan_timeout_seconds: self.bluetooth.scan_timeout_seconds,
            }),
        }
    }

    /// What skarn-auth is told (04 §1.8, contract A6, L5): `[lock] pam_service`, the expanded
    /// `pam_config_dir` and `[panel] polkit_agent`.
    pub fn auth_config(&self, lock: &LockConfig, env: &PathEnv) -> proto::AuthHelperConfig {
        proto::AuthHelperConfig {
            pam_service: lock.pam_service.as_str().to_owned(),
            pam_config_dir: lock.pam_config_dir.as_ref().map(|dir| dir.expand(env)),
            polkit_agent: self.polkit_agent,
        }
    }
}

/// `[panel] visibility`: when the bar shows (docs/PANEL.md, "The reactive bar").
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PanelVisibility {
    /// Always shown; reserves its zone; reacts to maximized windows.
    #[default]
    Always,
    /// Hidden until the pointer touches the edge; reserves nothing.
    Autohide,
    /// Hidden while a window overlaps it; revealed at the edge like `autohide`; reserves nothing.
    Dodge,
}

impl PanelVisibility {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PanelVisibility::Always => "always",
            PanelVisibility::Autohide => "autohide",
            PanelVisibility::Dodge => "dodge",
        }
    }

    /// Whether the bar can be hidden (and so reserves no zone).
    pub fn hides(self) -> bool {
        self != PanelVisibility::Always
    }
}

/// `[panel] position`: the edge of the output the bar is along. Along the top or the bottom the
/// bar is a row; along the left or the right it is a column, and its items stack (docs/PANEL.md,
/// "The bar's edge").
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum PanelPosition {
    #[default]
    Bottom,
    Top,
    Left,
    Right,
}

impl PanelPosition {
    /// Every position, in the order the settings offer them.
    pub const ALL: [PanelPosition; 4] = [
        PanelPosition::Bottom,
        PanelPosition::Top,
        PanelPosition::Left,
        PanelPosition::Right,
    ];

    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PanelPosition::Bottom => "bottom",
            PanelPosition::Top => "top",
            PanelPosition::Left => "left",
            PanelPosition::Right => "right",
        }
    }

    /// Whether the bar is a column (along the left or the right edge): its items stack and
    /// `[panel] height` is its width.
    pub fn vertical(self) -> bool {
        matches!(self, PanelPosition::Left | PanelPosition::Right)
    }
}

impl TryFrom<String> for PanelPosition {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        PanelPosition::ALL
            .into_iter()
            .find(|position| position.as_str() == text)
            .ok_or_else(|| {
                format!("unknown panel position {text:?} (\"bottom\", \"top\", \"left\" or \"right\")")
            })
    }
}

/// The most outputs `[panel] outputs` may list.
pub const MAX_OUTPUTS: usize = 16;

/// `[panel] outputs`: the outputs that get a bar. The names are not checked against the
/// connected outputs, which come and go.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PanelOutputs {
    /// `"all"`.
    #[default]
    All,
    /// `["DP-1", …]`: 1 ..= 16 output names.
    Only(Vec<String>),
}

impl PanelOutputs {
    /// Whether the output called `name` gets a bar.
    pub fn includes(&self, name: &str) -> bool {
        match self {
            PanelOutputs::All => true,
            PanelOutputs::Only(names) => names.iter().any(|listed| listed == name),
        }
    }
}

impl fmt::Display for PanelOutputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PanelOutputs::All => f.write_str("all"),
            PanelOutputs::Only(names) => write!(f, "{names:?}"),
        }
    }
}

impl Serialize for PanelOutputs {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PanelOutputs::All => serializer.serialize_str("all"),
            PanelOutputs::Only(names) => names.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PanelOutputs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = PanelOutputs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("\"all\" or a list of output names")
            }

            fn visit_str<E: de::Error>(self, text: &str) -> Result<PanelOutputs, E> {
                match text {
                    "all" => Ok(PanelOutputs::All),
                    _ => Err(E::custom(format!(
                        "outputs {text:?}: \"all\" or a list of output names ([\"{text}\"] for that one)"
                    ))),
                }
            }

            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<PanelOutputs, A::Error> {
                let mut names = Vec::new();
                while let Some(name) = seq.next_element::<String>()? {
                    if name.is_empty() {
                        return Err(de::Error::custom("outputs: an output name is empty"));
                    }
                    names.push(name);
                }
                if names.is_empty() || names.len() > MAX_OUTPUTS {
                    return Err(de::Error::custom(format!(
                        "outputs lists {} names (1 ..= {MAX_OUTPUTS}, or \"all\")",
                        names.len()
                    )));
                }
                Ok(PanelOutputs::Only(names))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// The longest clock format, in bytes.
pub const MAX_CLOCK_FORMAT: usize = 64;

/// How often a clock has to change: every minute, or every second when its format shows seconds
/// (contract A15). The wall clock (KIT.6) ticks at the finer of what the visible surfaces want.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Resolution {
    Minute,
    Second,
}

/// A strftime format for a clock or a date (`clock_format`, `clock_tooltip_format`,
/// `date_format`): at most 64 bytes, every item known to chrono (`%Q` is not), on one line (`%n`,
/// `%t` and control characters are refused: the bar has one line).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct ClockFormat(String);

impl ClockFormat {
    /// The format as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The format's items, for `format_with_items` (checked when the config was parsed).
    pub fn items(&self) -> StrftimeItems<'_> {
        StrftimeItems::new(&self.0)
    }

    /// [`Resolution::Second`] when the format shows seconds or anything finer (`%S`, `%T`, `%X`,
    /// `%r`, `%c`, `%s`, `%+`, fractional seconds), else [`Resolution::Minute`].
    pub fn resolution(&self) -> Resolution {
        let seconds = self.items().any(|item| match item {
            Item::Numeric(Numeric::Second | Numeric::Nanosecond | Numeric::Timestamp, _) => true,
            // `%+` and `%.f` and the like; `Internal` is only ever a fractional second here.
            Item::Fixed(Fixed::RFC3339 | Fixed::RFC2822 | Fixed::Internal(_)) => true,
            Item::Fixed(Fixed::Nanosecond | Fixed::Nanosecond3 | Fixed::Nanosecond6 | Fixed::Nanosecond9) => true,
            _ => false,
        });
        if seconds {
            Resolution::Second
        } else {
            Resolution::Minute
        }
    }
}

impl TryFrom<String> for ClockFormat {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text.len() > MAX_CLOCK_FORMAT {
            return Err(format!("the format {text:?} is longer than {MAX_CLOCK_FORMAT} bytes"));
        }
        if text.chars().any(char::is_control) {
            return Err(format!(
                "the format {text:?} holds a control character (a clock has one line)"
            ));
        }
        for item in StrftimeItems::new(&text) {
            match item {
                Item::Error => return Err(format!("the format {text:?} holds an unknown or incomplete % item")),
                Item::Space(space) if space.chars().any(char::is_control) => {
                    return Err(format!(
                        "the format {text:?} breaks the line (%n, %t): a clock has one line"
                    ))
                }
                _ => {}
            }
        }
        Ok(ClockFormat(text))
    }
}

/// `[panel] first_weekday`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Weekday {
    #[default]
    Monday,
    Tuesday,
    Wednesday,
    Thursday,
    Friday,
    Saturday,
    Sunday,
}

impl Weekday {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Weekday::Monday => "monday",
            Weekday::Tuesday => "tuesday",
            Weekday::Wednesday => "wednesday",
            Weekday::Thursday => "thursday",
            Weekday::Friday => "friday",
            Weekday::Saturday => "saturday",
            Weekday::Sunday => "sunday",
        }
    }

    /// chrono's day.
    pub fn to_chrono(self) -> chrono::Weekday {
        match self {
            Weekday::Monday => chrono::Weekday::Mon,
            Weekday::Tuesday => chrono::Weekday::Tue,
            Weekday::Wednesday => chrono::Weekday::Wed,
            Weekday::Thursday => chrono::Weekday::Thu,
            Weekday::Friday => chrono::Weekday::Fri,
            Weekday::Saturday => chrono::Weekday::Sat,
            Weekday::Sunday => chrono::Weekday::Sun,
        }
    }
}

/// A path in the panel's config (04 §1.2.1): a leading `~/`, `$HOME`, `$XDG_PICTURES_DIR`,
/// `$XDG_STATE_HOME`, `$XDG_DATA_HOME` and `$XDG_CACHE_HOME` (each also as `${…}`) are expanded,
/// any other `$NAME` is an error, and the result must be absolute. Kept as written (so it
/// serialises back the same) and expanded when used, so a moved home directory needs no reload.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct ConfigPath(String);

impl ConfigPath {
    /// The path as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path with its variables taken from `env`.
    pub fn expand(&self, env: &PathEnv) -> PathBuf {
        // Checked when parsed, so the pieces are there.
        let pieces = pieces(&self.0, Variables::BaseDirs).unwrap_or_default();
        let mut out = String::new();
        for piece in &pieces {
            match (piece, env.dir(piece)) {
                (Piece::Text(text), _) => out.push_str(text),
                (_, Some(dir)) => out.push_str(&dir.to_string_lossy()),
                (_, None) => {}
            }
        }
        PathBuf::from(out)
    }

    /// The path for the running user.
    pub fn resolve(&self) -> PathBuf {
        self.expand(&PathEnv::current())
    }
}

impl TryFrom<String> for ConfigPath {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text.is_empty() {
            return Err("the path is empty".into());
        }
        pieces(&text, Variables::BaseDirs)?;
        let path = ConfigPath(text);
        if !path.expand(&PathEnv::sample()).is_absolute() {
            return Err(format!(
                "{:?} is not an absolute path (start it with /, ~/, $HOME or an $XDG_… directory)",
                path.0
            ));
        }
        Ok(path)
    }
}

impl fmt::Display for ConfigPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `[panel.launcher]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LauncherConfig {
    /// The web search offered for what the launcher does not find.
    pub search_url: SearchUrl,
    /// The favourites (`""`: `$XDG_STATE_HOME/skarn/panel/favourites.json`, contract A17).
    #[serde(with = "optional_path")]
    pub favourites_file: Option<ConfigPath>,
    /// What runs `Terminal=true` applications, as shell words (`""`: `xdg-terminal-exec`).
    pub terminal: TerminalCommand,
    /// The launcher's calculator.
    pub calculator: Calculator,
    /// Fetch the ECB's exchange rates once a day for currency conversions.
    pub currency_rates: bool,
}

impl Default for LauncherConfig {
    fn default() -> Self {
        LauncherConfig {
            search_url: SearchUrl(DEFAULT_SEARCH_URL.into()),
            favourites_file: None,
            terminal: TerminalCommand::default(),
            calculator: Calculator::Auto,
            currency_rates: true,
        }
    }
}

impl LauncherConfig {
    /// The favourites file, expanded with `env`.
    pub fn favourites_path(&self, env: &PathEnv) -> PathBuf {
        match &self.favourites_file {
            Some(path) => path.expand(env),
            None => env.state.join("skarn/panel/favourites.json"),
        }
    }
}

/// `favourites_file`: `""` is `None`, both ways.
mod optional_path {
    use super::*;

    pub fn serialize<S: Serializer>(path: &Option<ConfigPath>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(path.as_ref().map_or("", ConfigPath::as_str))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<ConfigPath>, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.is_empty() {
            Ok(None)
        } else {
            ConfigPath::try_from(text).map(Some).map_err(de::Error::custom)
        }
    }
}

/// `[panel.launcher] search_url` when the config does not set one.
pub const DEFAULT_SEARCH_URL: &str = "https://duckduckgo.com/?q=%s";

/// A web search URL: `http` or `https`, a host, no white space, and `%s` exactly once (not in the
/// host), which becomes the percent-encoded query. It is opened with `xdg-open` as an argument,
/// never through a shell.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct SearchUrl(String);

impl SearchUrl {
    /// The URL as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The URL searching for `query`: `%s` replaced by the query with every byte but RFC 3986's
    /// unreserved characters percent-encoded.
    pub fn for_query(&self, query: &str) -> String {
        let mut encoded = String::with_capacity(query.len() * 3);
        for byte in query.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => encoded.push(byte as char),
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        self.0.replacen("%s", &encoded, 1)
    }
}

impl TryFrom<String> for SearchUrl {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let rest = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") => rest,
            _ => return Err(format!("search_url {text:?} is not an http:// or https:// URL")),
        };
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!("search_url {text:?} holds white space"));
        }
        let host = &rest[..rest.find(['/', '?', '#']).unwrap_or(rest.len())];
        if host.is_empty() || host.contains("%s") {
            return Err(format!("search_url {text:?} names no host (the query goes after it)"));
        }
        match text.matches("%s").count() {
            1 => Ok(SearchUrl(text)),
            n => Err(format!(
                "search_url {text:?} holds %s {n} times (once: where the query goes)"
            )),
        }
    }
}

/// The command `Terminal=true` applications are run in when `[panel.launcher] terminal` is empty:
/// the freedesktop standard's launcher, which picks the user's terminal.
pub const DEFAULT_TERMINAL: &str = "xdg-terminal-exec";

/// `[panel.launcher] terminal`: shell words (`"kitty"`, `"foot -e"`, `"'my term' --run"`), split
/// as a shell would but with nothing expanded; `""` is [`DEFAULT_TERMINAL`]. The application's
/// command follows the words.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct TerminalCommand(String);

impl TerminalCommand {
    /// The command as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The words to put before an application's command line.
    pub fn argv(&self) -> Vec<String> {
        match shell_words(&self.0) {
            Ok(words) if !words.is_empty() => words,
            _ => vec![DEFAULT_TERMINAL.to_owned()],
        }
    }
}

impl TryFrom<String> for TerminalCommand {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        shell_words(&text).map_err(|err| format!("terminal {text:?}: {err}"))?;
        Ok(TerminalCommand(text))
    }
}

impl fmt::Display for TerminalCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_empty() { DEFAULT_TERMINAL } else { &self.0 })
    }
}

/// Splits `text` into words as a POSIX shell does, without expanding anything: blanks separate
/// words, `'…'` is literal, `"…"` is literal but for `\"`, `\\`, `\$` and `` \` ``, and a
/// backslash outside quotes takes the next character literally.
pub fn shell_words(text: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => words.extend(word.take()),
            '\'' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("a ' is not closed".into()),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some('\n') => {}
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err("a \" is not closed".into()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("a \" is not closed".into()),
                    }
                }
            }
            '\\' => match chars.next() {
                Some(c) => word.get_or_insert_with(String::new).push(c),
                None => return Err("it ends in a lone \\".into()),
            },
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    Ok(words)
}

/// `[panel.launcher] calculator` (01's semantics, contract A3).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Calculator {
    /// `qalc` when it is installed, else the built-in engine.
    #[default]
    Auto,
    /// `qalc` only (nothing when it is missing).
    Qalc,
    /// The built-in engine only.
    Builtin,
    /// No calculator.
    Off,
}

impl Calculator {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Calculator::Auto => "auto",
            Calculator::Qalc => "qalc",
            Calculator::Builtin => "builtin",
            Calculator::Off => "off",
        }
    }
}

/// The longest `[panel.weather] place`, in bytes.
pub const MAX_PLACE: usize = 128;

/// `[panel.weather]`. With coordinates they are used as they are; else `place` is looked up once
/// (Open-Meteo's geocoding); else, with `ip_location`, the place is looked up by IP address once.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WeatherConfig {
    /// false: nothing is fetched and the card says the weather is off.
    pub enable: bool,
    /// A place name, at most 128 bytes.
    pub place: String,
    /// −90 ..= 90; with `longitude` or not at all.
    #[serde(deserialize_with = "latitude", skip_serializing_if = "Option::is_none")]
    pub latitude: Option<f64>,
    /// −180 ..= 180; with `latitude` or not at all.
    #[serde(deserialize_with = "longitude", skip_serializing_if = "Option::is_none")]
    pub longitude: Option<f64>,
    pub units: TemperatureUnits,
    /// 5 ..= 180.
    #[serde(deserialize_with = "refresh_minutes")]
    pub refresh_minutes: u32,
    /// Look the place up by IP address when neither a place nor coordinates are set.
    pub ip_location: bool,
}

impl Default for WeatherConfig {
    fn default() -> Self {
        WeatherConfig {
            enable: true,
            place: String::new(),
            latitude: None,
            longitude: None,
            units: TemperatureUnits::Celsius,
            refresh_minutes: 15,
            ip_location: true,
        }
    }
}

fn coordinate<'de, D: Deserializer<'de>>(deserializer: D, key: &str, limit: f64) -> Result<Option<f64>, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if (-limit..=limit).contains(&value) {
        Ok(Some(value))
    } else {
        Err(de::Error::custom(format!(
            "{key} {value} is outside -{limit} ..= {limit}"
        )))
    }
}

fn latitude<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    coordinate(deserializer, "latitude", 90.0)
}

fn longitude<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    coordinate(deserializer, "longitude", 180.0)
}

impl WeatherConfig {
    /// `(latitude, longitude)` when both are set.
    pub fn coordinates(&self) -> Option<(f64, f64)> {
        self.latitude.zip(self.longitude)
    }

    /// The checks between keys, as a `deserialize_with` of the table (the error points at it).
    fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<WeatherConfig, D::Error> {
        let config = WeatherConfig::deserialize(deserializer)?;
        if config.latitude.is_some() != config.longitude.is_some() {
            return Err(de::Error::custom(
                "[panel.weather] sets one of latitude and longitude: set both or neither",
            ));
        }
        if config.place.len() > MAX_PLACE {
            return Err(de::Error::custom(format!(
                "[panel.weather] place is longer than {MAX_PLACE} bytes"
            )));
        }
        Ok(config)
    }
}

/// `[panel.weather] units`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TemperatureUnits {
    #[default]
    Celsius,
    Fahrenheit,
}

impl TemperatureUnits {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            TemperatureUnits::Celsius => "celsius",
            TemperatureUnits::Fahrenheit => "fahrenheit",
        }
    }
}

/// `[panel.notifications]` (contract A18 for the toasts' timing).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationsConfig {
    /// Own `org.freedesktop.Notifications`; false leaves it to another daemon.
    pub enable: bool,
    /// Notifications kept in the history, 0 ..= 1000 (0: toasts only).
    #[serde(deserialize_with = "notification_history_size")]
    pub history_size: u32,
    /// Days an entry is kept, 0 ..= 365 (0: until `history_size` pushes it out).
    #[serde(deserialize_with = "history_days")]
    pub history_days: u32,
    /// The reading-time clamp of a toast, in seconds: 1 ..= 60 …
    #[serde(deserialize_with = "toast_min_seconds")]
    pub toast_min_seconds: f32,
    /// … and `toast_min_seconds` ..= 300.
    #[serde(deserialize_with = "toast_max_seconds")]
    pub toast_max_seconds: f32,
    /// true: a sender's `expire_timeout` can lengthen its toast (never shorten it).
    pub honour_app_timeout: bool,
    /// Critical notifications toast while Do Not Disturb is on.
    pub critical_in_dnd: bool,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        NotificationsConfig {
            enable: true,
            history_size: 200,
            history_days: 7,
            toast_min_seconds: 4.0,
            toast_max_seconds: 20.0,
            honour_app_timeout: false,
            critical_in_dnd: true,
        }
    }
}

impl NotificationsConfig {
    /// The checks between keys, as a `deserialize_with` of the table.
    fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<NotificationsConfig, D::Error> {
        let config = NotificationsConfig::deserialize(deserializer)?;
        if config.toast_max_seconds < config.toast_min_seconds {
            return Err(de::Error::custom(format!(
                "[panel.notifications] toast_max_seconds {} is less than toast_min_seconds {}",
                config.toast_max_seconds, config.toast_min_seconds
            )));
        }
        Ok(config)
    }
}

/// `[panel.clipboard]` (contract A3, A21, U7).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ClipboardConfig {
    /// Record the clipboard history; false feeds the helper nothing (the history on disk stays).
    pub enable: bool,
    /// Keep the history on disk (`$XDG_STATE_HOME/skarn/panel/clipboard/`); false: in memory only.
    pub persist: bool,
    /// Entries kept, 1 ..= 1000.
    #[serde(deserialize_with = "clipboard_history_size")]
    pub history_size: u32,
    /// Larger offers are not recorded, 1 ..= 256 MiB.
    #[serde(deserialize_with = "max_item_mib")]
    pub max_item_mib: u32,
    /// App ids whose selections are never recorded. Offers a password manager marks secret never
    /// are, whatever this says.
    pub ignore_apps: Vec<String>,
    /// Record what sandboxed (Flatpak) applications copy.
    pub record_sandboxed: bool,
    /// What Skarn keeps of a selection to serve it after its owner went away, in MiB for all its
    /// mime types together; 0: nothing is kept, a selection goes with its owner. 0 ..= 256.
    #[serde(deserialize_with = "persist_max_mib")]
    pub persist_max_mib: u32,
    /// Keep the primary selection too (the clipboard always is, unless `persist_max_mib` is 0).
    pub persist_primary: bool,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        ClipboardConfig {
            enable: true,
            persist: true,
            history_size: 500,
            max_item_mib: 32,
            ignore_apps: vec!["org.keepassxc.KeePassXC".into()],
            record_sandboxed: true,
            persist_max_mib: 32,
            persist_primary: false,
        }
    }
}

/// `[panel.wallpaper]` (contract L4, A23). Skarn draws the wallpaper below the background layer.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WallpaperConfig {
    /// Draw the wallpaper (with the panel on).
    pub enable: bool,
    /// The folder the picker shows, scanned recursively.
    pub folder: ConfigPath,
    /// How an image fills an output of another shape.
    pub fill: WallpaperFill,
    /// The cross-fade to a new wallpaper, 0 ..= 2000 ms.
    #[serde(deserialize_with = "transition_ms")]
    pub transition_ms: u32,
}

/// `[panel.wallpaper] folder` when the config does not set one.
pub const DEFAULT_WALLPAPER_FOLDER: &str = "$XDG_PICTURES_DIR/Wallpapers";

impl Default for WallpaperConfig {
    fn default() -> Self {
        WallpaperConfig {
            enable: true,
            folder: ConfigPath(DEFAULT_WALLPAPER_FOLDER.into()),
            fill: WallpaperFill::Cover,
            transition_ms: 400,
        }
    }
}

/// `[panel.wallpaper] fill`; CFG.3 maps it to the wire's `WallpaperFill` (contract A6).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WallpaperFill {
    /// Scaled to cover the output, the overflow cut off.
    #[default]
    Cover,
    /// Scaled to fit inside the output, `panel_desktop` around it.
    Contain,
    /// Scaled to the output's shape.
    Stretch,
}

impl WallpaperFill {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            WallpaperFill::Cover => "cover",
            WallpaperFill::Contain => "contain",
            WallpaperFill::Stretch => "stretch",
        }
    }
}

/// `[panel.mixer]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MixerConfig {
    /// The sliders' top, in percent, 100 ..= 150.
    #[serde(deserialize_with = "max_volume")]
    pub max_volume: u32,
    /// A wheel notch or a volume key, in percentage points, 1 ..= 25.
    #[serde(deserialize_with = "step")]
    pub step: u32,
}

impl Default for MixerConfig {
    fn default() -> Self {
        MixerConfig {
            max_volume: 100,
            step: 5,
        }
    }
}

/// `[panel.tray]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct TrayConfig {
    /// Be the `org.kde.StatusNotifierWatcher` and draw the tray; false claims no name.
    pub enable: bool,
}

impl Default for TrayConfig {
    fn default() -> Self {
        TrayConfig { enable: true }
    }
}

/// `[panel.network] show_in_bar` and `[panel.bluetooth] show_in_bar` (05 §3).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ShowInBar {
    /// The button shows when there is something for it to show: the Network button whenever
    /// `enable` is on (its popup carries the "NetworkManager is not running" message), the
    /// Bluetooth button when BlueZ is on the bus, an adapter exists in sysfs or rfkill lists a
    /// Bluetooth switch.
    #[default]
    Auto,
    /// The button shows while `enable` is on.
    Always,
    /// No button; `panel-toggle network` and `panel-toggle bluetooth` still open the popup.
    Never,
}

impl ShowInBar {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            ShowInBar::Auto => "auto",
            ShowInBar::Always => "always",
            ShowInBar::Never => "never",
        }
    }
}

/// `[panel.network]` (05 §3.1): the Network button and popup, and NetworkManager's client and
/// secret agent in the helper.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkConfig {
    /// Be NetworkManager's client and secret agent and show the button; false shows no button,
    /// makes no D-Bus call and registers no agent. Applies on reload.
    pub enable: bool,
    pub show_in_bar: ShowInBar,
    /// How often the open popup asks for a Wi-Fi scan, 10 ..= 120, or 0: only when it opens and on
    /// the rescan button.
    #[serde(deserialize_with = "scan_seconds")]
    pub scan_seconds: u32,
    /// Register as NetworkManager's secret agent (the prompts for wrong or missing secrets);
    /// false leaves it to nm-applet or another agent. Applies on reload.
    pub agent: bool,
    /// The "Network settings" button's command as shell words; `""` is `nm-connection-editor`
    /// when it is installed (the button is hidden when it is not).
    pub settings_command: SettingsCommand,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        NetworkConfig {
            enable: true,
            show_in_bar: ShowInBar::Auto,
            scan_seconds: 10,
            agent: true,
            settings_command: SettingsCommand::default(),
        }
    }
}

/// `[panel.bluetooth]` (05 §3.2): the Bluetooth button and popup, and BlueZ's client and pairing
/// agent in the helper.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BluetoothConfig {
    /// Be BlueZ's client and pairing agent and show the button; false: nothing is called or
    /// registered. Applies on reload.
    pub enable: bool,
    pub show_in_bar: ShowInBar,
    /// Register the pairing agent and ask to be the default one; false leaves it to another
    /// program. Applies on reload.
    pub agent: bool,
    /// The most one open popup scans for devices, 30 ..= 3600, or 0: until it closes.
    #[serde(deserialize_with = "scan_timeout_seconds")]
    pub scan_timeout_seconds: u32,
    /// Hide devices BlueZ knows only by their address (KDE's behaviour) instead of listing them
    /// below the named ones.
    pub hide_unnamed: bool,
    /// The "Bluetooth settings" button's command as shell words; `""` is `blueman-manager` when it
    /// is installed (the button is hidden when it is not).
    pub settings_command: SettingsCommand,
}

impl Default for BluetoothConfig {
    fn default() -> Self {
        BluetoothConfig {
            enable: true,
            show_in_bar: ShowInBar::Auto,
            agent: true,
            scan_timeout_seconds: 600,
            hide_unnamed: false,
            settings_command: SettingsCommand::default(),
        }
    }
}

/// `[panel.network] settings_command`: shell words (`"nm-connection-editor"`,
/// `"kcmshell6 kcm_networkmanagement"`), split as [`shell_words`] does with nothing expanded; `""`
/// is the default, [`DEFAULT_SETTINGS_COMMAND`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String")]
pub struct SettingsCommand(String);

/// What the "Network settings" button runs when `settings_command` is empty.
pub const DEFAULT_SETTINGS_COMMAND: &str = "nm-connection-editor";

/// What the "Bluetooth settings" button runs when `[panel.bluetooth] settings_command` is empty.
pub const DEFAULT_BLUETOOTH_SETTINGS_COMMAND: &str = "blueman-manager";

impl SettingsCommand {
    /// The command as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The program and its arguments; [`DEFAULT_SETTINGS_COMMAND`] when none is configured.
    pub fn argv(&self) -> Vec<String> {
        match shell_words(&self.0) {
            Ok(words) if !words.is_empty() => words,
            _ => vec![DEFAULT_SETTINGS_COMMAND.to_owned()],
        }
    }

    /// The program and its arguments; `default` when none is configured.
    pub fn argv_or(&self, default: &str) -> Vec<String> {
        match shell_words(&self.0) {
            Ok(words) if !words.is_empty() => words,
            _ => vec![default.to_owned()],
        }
    }

    /// Whether the user named a command (the button is then shown without looking for the
    /// default program).
    pub fn is_custom(&self) -> bool {
        !self.0.trim().is_empty()
    }
}

impl TryFrom<String> for SettingsCommand {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        shell_words(&text).map_err(|err| format!("settings_command {text:?}: {err}"))?;
        Ok(SettingsCommand(text))
    }
}

/// `[panel.system_monitor]`.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SystemMonitorConfig {
    /// Where the GPU's load and memory come from.
    pub gpu: GpuSource,
}

/// `[panel.system_monitor] gpu`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GpuSource {
    /// NVML, then amdgpu's sysfs files, else "No GPU".
    #[default]
    Auto,
    Nvidia,
    Amd,
    None,
}

impl GpuSource {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            GpuSource::Auto => "auto",
            GpuSource::Nvidia => "nvidia",
            GpuSource::Amd => "amd",
            GpuSource::None => "none",
        }
    }
}

// The config's enums on the wire (contract A6). Separate types, so that the wire's variant order
// (its format) and the config's spellings can change apart.

impl From<Calculator> for proto::CalcMode {
    fn from(calculator: Calculator) -> Self {
        match calculator {
            Calculator::Auto => proto::CalcMode::Auto,
            Calculator::Qalc => proto::CalcMode::Qalc,
            Calculator::Builtin => proto::CalcMode::Builtin,
            Calculator::Off => proto::CalcMode::Off,
        }
    }
}

impl From<TemperatureUnits> for proto::TemperatureUnits {
    fn from(units: TemperatureUnits) -> Self {
        match units {
            TemperatureUnits::Celsius => proto::TemperatureUnits::Celsius,
            TemperatureUnits::Fahrenheit => proto::TemperatureUnits::Fahrenheit,
        }
    }
}

impl From<GpuSource> for proto::GpuSource {
    fn from(gpu: GpuSource) -> Self {
        match gpu {
            GpuSource::Auto => proto::GpuSource::Auto,
            GpuSource::Nvidia => proto::GpuSource::Nvidia,
            GpuSource::Amd => proto::GpuSource::Amd,
            GpuSource::None => proto::GpuSource::None,
        }
    }
}

/// `[panel.wallpaper] fill` in `Req::WallpaperDecode` (contract A6, A23; CORE.3 sends it).
impl From<WallpaperFill> for skarn_panel_proto::panel::WallpaperFill {
    fn from(fill: WallpaperFill) -> Self {
        use skarn_panel_proto::panel::WallpaperFill as Wire;
        match fill {
            WallpaperFill::Cover => Wire::Cover,
            WallpaperFill::Contain => Wire::Contain,
            WallpaperFill::Stretch => Wire::Stretch,
        }
    }
}

/// What a reload changed for the panel, by who has to act on it (04 §1.6, contract A24): each
/// class names the keys whose change it reports, and the bodies of
/// [`Skarn::on_panel_config_changed`] each look at theirs. The new values are in
/// [`crate::panel::Panel::config`] (and [`Skarn::config`]) by the time the hook runs.
///
/// Every class is reported whether the panel is on or off; a body does nothing while
/// `self.panel.enabled` is false, and switching the panel on builds everything from the config
/// as it then is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelConfigDiff {
    /// `[general] panel`, when it changed: the helpers start or stop, the surfaces open or close,
    /// the panel's default binds come or go (CORE.2, KIT.7, CMP.1; `compile_binds` reads it).
    pub enabled: Option<bool>,
    /// The surfaces and their layout: `[panel] position`, `height`, `floating`, `margin`,
    /// `radius`, `font`, `font_size`, `outputs`, `workspace_pills`, `[panel.wallpaper] enable` and
    /// the `enable` and `show_in_bar` of `[panel.network]` and `[panel.bluetooth]`
    /// (relaid out at the next frame; a new height, `floating` or `margin` moves the zone; `outputs` and the wallpaper open or close surfaces). KIT.7.
    pub layout: bool,
    /// The clocks: `clock_format`, `clock_tooltip_format`, `date_format`, `first_weekday` (the
    /// next tick; the wall clock re-arms, a format gaining seconds ticks every second).
    pub clock: bool,
    /// The panel's colours: `[decorations] accent` and the `panel_*` keys, and its shadows:
    /// `[shadows] panel`, `panel_size`, `panel_opacity` (the theme rebuilt, a restyle at the
    /// next frame). The titlebar keys and the windows' shadows are not the panel's.
    pub theme: bool,
    /// `[panel.effects]`: the popups' least background alpha follows whether a table blurs them
    /// (the theme rebuilt); the surfaces' own resolution follows the effects' generation, which
    /// every apply moves, `[[panel_rule]]` and `[blur]` included.
    pub effects: bool,
    /// `[panel.launcher] search_url` and `terminal`: read at their next use.
    pub launcher: bool,
    /// What the components read when they next need it: the toasts' timing
    /// (`toast_min_seconds`, `toast_max_seconds`, `honour_app_timeout`, `critical_in_dnd`),
    /// `[panel.mixer]`, `[panel.network] settings_command`, `[panel.bluetooth] hide_unnamed` and `settings_command`,
    /// `[panel.wallpaper] fill` and `transition_ms`, and `[panel.clipboard] ignore_apps` (Skarn
    /// filters offers before the helper sees them, A21), `persist_max_mib` and `persist_primary`.
    pub components: bool,
    /// `[idle] lock_after`, `screen_off_after` and the `lock_inhibit_*` and
    /// `screen_off_inhibit_*` flags: re-armed, counting from now (L5).
    pub idle: bool,
    /// skarn-panel-helper's config, when any key it is built from changed
    /// ([`PanelConfig::helper_config`]): sent as `ToHelper::Config`. `sandbox` applies at the
    /// helper's next start; a favourites file in another directory restarts it under the sandbox
    /// (A28, CORE.2).
    pub helper: Option<proto::PanelHelperConfig>,
    /// skarn-auth's config, when it changed ([`PanelConfig::auth_config`]): sent as
    /// `ToAuth::Config`.
    pub auth: Option<proto::AuthHelperConfig>,
}

impl PanelConfigDiff {
    /// The change from `old` to `new`, with paths expanded with `env`.
    pub fn between(old: &Config, new: &Config, env: &PathEnv) -> PanelConfigDiff {
        let helper = |config: &Config| config.panel.helper_config(&config.lock, &config.decorations, env);
        let auth = |config: &Config| config.panel.auth_config(&config.lock, env);
        let (new_helper, new_auth) = (helper(new), auth(new));
        PanelConfigDiff {
            enabled: (old.general.panel != new.general.panel).then_some(new.general.panel),
            layout: layout_keys(&old.panel) != layout_keys(&new.panel),
            clock: clock_keys(&old.panel) != clock_keys(&new.panel),
            theme: theme_keys(&old.decorations) != theme_keys(&new.decorations)
                || old.shadows.panel_look() != new.shadows.panel_look(),
            effects: old.panel.effects != new.panel.effects,
            launcher: launcher_keys(&old.panel) != launcher_keys(&new.panel),
            components: component_keys(&old.panel) != component_keys(&new.panel),
            idle: (
                old.idle.lock_after,
                old.idle.screen_off_after,
                old.idle.lock_inhibit_fullscreen,
                old.idle.lock_inhibit_mpris,
                old.idle.screen_off_inhibit_fullscreen,
                old.idle.screen_off_inhibit_mpris,
            ) != (
                new.idle.lock_after,
                new.idle.screen_off_after,
                new.idle.lock_inhibit_fullscreen,
                new.idle.lock_inhibit_mpris,
                new.idle.screen_off_inhibit_fullscreen,
                new.idle.screen_off_inhibit_mpris,
            ),
            helper: (helper(old) != new_helper).then_some(new_helper),
            auth: (auth(old) != new_auth).then_some(new_auth),
        }
    }

    /// Whether nothing of the panel changed.
    pub fn is_empty(&self) -> bool {
        *self == PanelConfigDiff::default()
    }

    /// The names of the classes that changed, for the log.
    pub fn names(&self) -> Vec<&'static str> {
        [
            ("enabled", self.enabled.is_some()),
            ("layout", self.layout),
            ("clock", self.clock),
            ("theme", self.theme),
            ("effects", self.effects),
            ("launcher", self.launcher),
            ("components", self.components),
            ("idle", self.idle),
            ("helper", self.helper.is_some()),
            ("auth", self.auth.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, changed)| changed.then_some(name))
        .collect()
    }
}

// The keys of each class of `PanelConfigDiff`, compared as tuples. Every key of `[panel]` is in
// one of them or in the helpers' configs; the diff's tests change each key in turn.

fn layout_keys(panel: &PanelConfig) -> impl PartialEq + '_ {
    (
        (panel.position, panel.height, panel.floating, panel.margin, panel.radius),
        (
            panel.visibility,
            panel.reactive_maximized,
            panel.reactive_duration_ms,
            panel.autohide_delay_ms,
            panel.autohide_hot_zone_px,
        ),
        &panel.font,
        panel.font_size,
        &panel.outputs,
        panel.workspace_pills,
        panel.wallpaper.enable,
        // The two buttons come and go with the bar's items.
        (panel.network.enable, panel.network.show_in_bar),
        (panel.bluetooth.enable, panel.bluetooth.show_in_bar),
    )
}

fn clock_keys(panel: &PanelConfig) -> impl PartialEq + '_ {
    (
        &panel.clock_format,
        &panel.clock_tooltip_format,
        &panel.date_format,
        panel.first_weekday,
    )
}

fn theme_keys(decorations: &DecorationsConfig) -> impl PartialEq {
    let d = decorations;
    [
        d.accent,
        d.panel_background,
        d.panel_popup_background,
        d.panel_card,
        d.panel_card_hover,
        d.panel_card_active,
        d.panel_border,
        d.panel_divider,
        d.panel_text,
        d.panel_subtext,
        d.panel_on_accent,
        d.panel_negative,
        d.panel_neutral,
        d.panel_positive,
        d.panel_desktop,
    ]
}

fn launcher_keys(panel: &PanelConfig) -> impl PartialEq + '_ {
    (&panel.launcher.search_url, &panel.launcher.terminal)
}

fn component_keys(panel: &PanelConfig) -> impl PartialEq + '_ {
    let notifications = &panel.notifications;
    (
        (
            notifications.toast_min_seconds,
            notifications.toast_max_seconds,
            notifications.honour_app_timeout,
            notifications.critical_in_dnd,
        ),
        &panel.mixer,
        &panel.network.settings_command,
        panel.bluetooth.hide_unnamed,
        &panel.bluetooth.settings_command,
        panel.wallpaper.fill,
        panel.wallpaper.transition_ms,
        &panel.clipboard.ignore_apps,
        panel.clipboard.persist_max_mib,
        panel.clipboard.persist_primary,
    )
}

impl Skarn {
    /// Applies `new`'s panel keys after a reload from `old` (04 §1.6): records `[general] panel`
    /// and `[panel]` in [`Skarn::panel`], gives the kit the panel's font family (L7), and tells
    /// the areas what changed through [`Skarn::on_panel_config_changed`], unless nothing did.
    /// Called by [`Skarn::try_reload_config`] after [`Skarn::apply_config`].
    pub fn apply_panel_config(&mut self, old: &Config, new: &Config) {
        // Switching the panel off waits while its lock screen holds the session (S2 CMP.14).
        let deferred = self.panel_lock_defers(old, new);
        let (old, new) = match &deferred {
            Some((old, new)) => (old, new),
            None => (old, new),
        };
        let diff = PanelConfigDiff::between(old, new, &PathEnv::current());
        self.panel.enabled = new.general.panel;
        if self.panel.config != new.panel {
            self.panel.config = new.panel.clone();
        }
        self.decorations.set_panel_font(&new.panel.font);
        if diff.is_empty() {
            return;
        }
        match diff.enabled {
            Some(true) => info!("panel switched on"),
            Some(false) => info!("panel switched off"),
            None => {}
        }
        debug!(changed = ?diff.names(), "panel config changed");
        self.on_panel_config_changed(&diff);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::parse;

    /// `[panel]` (or a sub-table) of `text`.
    fn panel(text: &str) -> Result<PanelConfig, String> {
        parse(text).map(|config| config.panel)
    }

    /// The error for `text`, which must name a line and a column.
    fn error(text: &str) -> String {
        let err = panel(text).expect_err(text);
        assert!(err.starts_with("line ") && err.contains(", column "), "{err}");
        err
    }

    fn env() -> PathEnv {
        PathEnv {
            home: "/home/me".into(),
            pictures: "/data/Bilder".into(),
            state: "/home/me/.state".into(),
            data: "/home/me/.data".into(),
            cache: "/home/me/.cache".into(),
        }
    }

    #[test]
    fn every_default_is_04s_with_the_contracts_amendments() {
        let config = panel("").unwrap();
        assert_eq!(config, PanelConfig::default());
        assert!(parse("").unwrap().general.panel, "the panel is on by default");
        // `[panel.effects]`: a table for every group and kind, all empty (built apart: the `json!`
        // macro's recursion limit).
        let tables = [
            "all",
            "popups",
            "menus",
            "covers",
            "bar",
            "launcher",
            "calendar",
            "notifications",
            "mixer",
            "network",
            "bluetooth",
            "control_centre",
            "task_preview",
            "task_overflow",
            "clipboard",
            "wallpaper_picker",
            "power_grid",
            "task_menu",
            "tray_menu",
            "tooltip",
            "toast",
            "lock",
        ];
        let effects: serde_json::Map<String, serde_json::Value> =
            tables.into_iter().map(|name| (name.to_owned(), json!({}))).collect();
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            json!({
                "position": "bottom", "height": 46, "floating": true, "margin": 8, "radius": null,
                "visibility": "always", "reactive_maximized": true, "reactive_duration_ms": 180,
                "autohide_delay_ms": 400, "autohide_hot_zone_px": 2,
                "font": "JetBrainsMono Nerd Font", "font_size": 13.0,
                "outputs": "all", "workspace_pills": true, "clock_format": "%H:%M",
                "clock_tooltip_format": "%H:%M:%S", "date_format": "%d/%m/%Y", "first_weekday": "monday",
                "polkit_agent": true, "sandbox": true,
                "launcher": {"search_url": "https://duckduckgo.com/?q=%s", "favourites_file": "", "terminal": "",
                             "calculator": "auto", "currency_rates": true},
                "weather": {"enable": true, "place": "", "units": "celsius", "refresh_minutes": 15,
                            "ip_location": true},
                "notifications": {"enable": true, "history_size": 200, "history_days": 7,
                                  "toast_min_seconds": 4.0, "toast_max_seconds": 20.0,
                                  "honour_app_timeout": false, "critical_in_dnd": true},
                "clipboard": {"enable": true, "persist": true, "history_size": 500, "max_item_mib": 32,
                              "ignore_apps": ["org.keepassxc.KeePassXC"], "record_sandboxed": true,
                              "persist_max_mib": 32, "persist_primary": false},
                "wallpaper": {"enable": true, "folder": "$XDG_PICTURES_DIR/Wallpapers", "fill": "cover",
                              "transition_ms": 400},
                "mixer": {"max_volume": 100, "step": 5},
                "tray": {"enable": true},
                "network": {"enable": true, "show_in_bar": "auto", "scan_seconds": 10, "agent": true,
                            "settings_command": ""},
                "bluetooth": {"enable": true, "show_in_bar": "auto", "agent": true, "scan_timeout_seconds": 600,
                              "hide_unnamed": false, "settings_command": ""},
                "system_monitor": {"gpu": "auto"},
                "effects": effects
            })
        );
        let env = env();
        assert_eq!(
            config.launcher.favourites_path(&env),
            PathBuf::from("/home/me/.state/skarn/panel/favourites.json")
        );
        assert_eq!(
            config.wallpaper.folder.expand(&env),
            PathBuf::from("/data/Bilder/Wallpapers")
        );
        assert_eq!(config.launcher.terminal.argv(), ["xdg-terminal-exec"]);
        assert_eq!(config.weather.coordinates(), None);
    }

    #[test]
    fn every_bound_is_accepted_and_the_next_value_refused() {
        // (table, key, lowest, highest, below, above)
        let bounds = [
            ("panel", "height", "32", "96", "31", "97"),
            ("panel", "margin", "0", "64", "-1", "65"),
            ("panel", "radius", "0", "64", "-1", "65"),
            ("panel", "reactive_duration_ms", "0", "2000", "-1", "2001"),
            ("panel", "autohide_delay_ms", "0", "10000", "-1", "10001"),
            ("panel", "autohide_hot_zone_px", "1", "16", "0", "17"),
            ("panel", "font_size", "8.0", "32.0", "7.9", "32.1"),
            ("panel.weather", "refresh_minutes", "5", "180", "4", "181"),
            ("panel.notifications", "history_size", "0", "1000", "-1", "1001"),
            ("panel.notifications", "history_days", "0", "365", "-1", "366"),
            ("panel.notifications", "toast_min_seconds", "1.0", "20.0", "0.9", "60.1"),
            (
                "panel.notifications",
                "toast_max_seconds",
                "4.0",
                "300.0",
                "0.9",
                "300.1",
            ),
            ("panel.clipboard", "history_size", "1", "1000", "0", "1001"),
            ("panel.clipboard", "max_item_mib", "1", "256", "0", "257"),
            ("panel.clipboard", "persist_max_mib", "0", "256", "-1", "257"),
            ("panel.wallpaper", "transition_ms", "0", "2000", "-1", "2001"),
            ("panel.mixer", "max_volume", "100", "150", "99", "151"),
            ("panel.mixer", "step", "1", "25", "0", "26"),
            ("panel.network", "scan_seconds", "10", "120", "9", "121"),
            ("panel.bluetooth", "scan_timeout_seconds", "30", "3600", "29", "3601"),
            ("panel.weather", "latitude", "-90.0", "90.0", "-90.1", "90.1"),
            ("panel.weather", "longitude", "-180.0", "180.0", "-180.1", "180.1"),
        ];
        for (table, key, lowest, highest, below, above) in bounds {
            // A coordinate needs its partner.
            let partner = match key {
                "latitude" => "longitude = 0.0\n",
                "longitude" => "latitude = 0.0\n",
                _ => "",
            };
            for good in [lowest, highest] {
                let text = format!("[{table}]\n{partner}{key} = {good}\n");
                assert!(panel(&text).is_ok(), "{text}: {:?}", panel(&text));
            }
            let line = if partner.is_empty() { 2 } else { 3 };
            for bad in [below, above] {
                let text = format!("[{table}]\n{partner}{key} = {bad}\n");
                let err = error(&text);
                assert!(err.starts_with(&format!("line {line}, column ")), "{text}: {err}");
            }
        }
        // The top of toast_min_seconds (60) needs a toast_max_seconds above it.
        assert!(panel("[panel.notifications]\ntoast_min_seconds = 60\ntoast_max_seconds = 60\n").is_ok());
        // Not a number at all.
        assert!(error("[panel]\nfont_size = nan\n").contains("font_size"));
        assert!(error("[panel]\nheight = \"46\"\n").starts_with("line 2"));
        // The toast clamp may not be upside down.
        let err = error("[panel.notifications]\ntoast_min_seconds = 10\ntoast_max_seconds = 5\n");
        assert!(
            err.contains("toast_max_seconds 5 is less than toast_min_seconds 10"),
            "{err}"
        );
    }

    /// `[panel.network]` and `[panel.bluetooth]` (05 §3): the defaults, 0 as "off" for the two
    /// timings and nothing between it and the lowest value, `show_in_bar`'s three words, and the
    /// settings command as shell words.
    #[test]
    fn the_network_and_bluetooth_tables() {
        let config = PanelConfig::default();
        assert!(config.network.enable && config.network.agent && config.network.scan_seconds == 10);
        assert_eq!(config.network.show_in_bar, ShowInBar::Auto);
        assert_eq!(config.network.settings_command.argv(), ["nm-connection-editor"]);
        assert!(!config.network.settings_command.is_custom());
        assert!(config.bluetooth.enable && config.bluetooth.agent && !config.bluetooth.hide_unnamed);
        assert_eq!(config.bluetooth.scan_timeout_seconds, 600);

        for good in ["0", "10", "120"] {
            assert!(panel(&format!("[panel.network]\nscan_seconds = {good}\n")).is_ok(), "{good}");
        }
        for bad in ["1", "9", "121", "-1", "\"10\""] {
            let err = error(&format!("[panel.network]\nscan_seconds = {bad}\n"));
            assert!(err.starts_with("line 2, column 16"), "{bad}: {err}");
        }
        assert!(error("[panel.network]\nscan_seconds = 5\n").contains("scan_seconds 5 is neither 0 nor within 10 ..= 120"));
        for good in ["0", "30", "3600"] {
            assert!(
                panel(&format!("[panel.bluetooth]\nscan_timeout_seconds = {good}\n")).is_ok(),
                "{good}"
            );
        }
        for bad in ["1", "29", "3601"] {
            let err = error(&format!("[panel.bluetooth]\nscan_timeout_seconds = {bad}\n"));
            assert!(err.contains("scan_timeout_seconds"), "{bad}: {err}");
        }
        for (word, value) in [
            ("auto", ShowInBar::Auto),
            ("always", ShowInBar::Always),
            ("never", ShowInBar::Never),
        ] {
            let text = format!("[panel.network]\nshow_in_bar = {word:?}\n[panel.bluetooth]\nshow_in_bar = {word:?}\n");
            let config = panel(&text).unwrap();
            assert_eq!((config.network.show_in_bar, config.bluetooth.show_in_bar), (value, value));
            assert_eq!(value.as_str(), word);
        }
        assert!(error("[panel.network]\nshow_in_bar = \"sometimes\"\n").starts_with("line 2, column 15"));
        assert!(error("[panel.bluetooth]\nshow_in_bar = true\n").starts_with("line 2"));

        let custom = panel("[panel.network]\nsettings_command = \"kcmshell6 'kcm networkmanagement'\"\n").unwrap();
        assert_eq!(custom.network.settings_command.argv(), ["kcmshell6", "kcm networkmanagement"]);
        assert!(custom.network.settings_command.is_custom());
        assert!(error("[panel.network]\nsettings_command = \"'open\"\n").contains("settings_command"));
        // Only blanks: the default.
        let blank = panel("[panel.network]\nsettings_command = \"  \"\n").unwrap();
        assert_eq!(blank.network.settings_command.argv(), ["nm-connection-editor"]);
        assert!(!blank.network.settings_command.is_custom());
    }

    #[test]
    fn the_bar_goes_on_any_edge() {
        for (text, position, vertical) in [
            ("bottom", PanelPosition::Bottom, false),
            ("top", PanelPosition::Top, false),
            ("left", PanelPosition::Left, true),
            ("right", PanelPosition::Right, true),
        ] {
            let parsed = panel(&format!("[panel]\nposition = \"{text}\"\n")).unwrap().position;
            assert_eq!((parsed, parsed.vertical(), parsed.as_str()), (position, vertical, text));
        }
        assert_eq!(PanelConfig::default().position, PanelPosition::Bottom);
        let err = error("[panel]\nposition = \"middle\"\n");
        assert_eq!(
            err,
            "line 2, column 12: unknown panel position \"middle\" (\"bottom\", \"top\", \"left\" or \"right\")"
        );
        // The spelling is exact.
        assert!(error("[panel]\nposition = \"Top\"\n").contains("unknown panel position"));
    }

    #[test]
    fn coordinates_come_in_pairs() {
        let err = error("[panel.weather]\nlatitude = 59.33\n");
        assert!(err.contains("set both or neither"), "{err}");
        assert!(error("[panel.weather]\nlongitude = 18.07\n").contains("set both or neither"));
        let config = panel("[panel.weather]\nlatitude = 59.33\nlongitude = 18.07\n").unwrap();
        assert_eq!(config.weather.coordinates(), Some((59.33, 18.07)));
        let long = format!("[panel.weather]\nplace = \"{}\"\n", "x".repeat(MAX_PLACE + 1));
        assert!(error(&long).contains("longer than 128 bytes"));
        let place = format!("[panel.weather]\nplace = \"{}\"\n", "x".repeat(MAX_PLACE));
        assert!(panel(&place).is_ok());
        assert!(error("[panel.weather]\nunits = \"kelvin\"\n").starts_with("line 2"));
    }

    #[test]
    fn search_urls() {
        let url = |text: &str| panel(&format!("[panel.launcher]\nsearch_url = {text:?}\n"));
        for bad in [
            "https://example.org/search",
            "https://example.org/?q=%s&also=%s",
            "javascript:alert(%s)",
            "file:///tmp/%s",
            "ftp://example.org/%s",
            "https:///?q=%s",
            "https://%s.example.org/",
            "https://example.org/?q=%s now",
            "example.org/?q=%s",
        ] {
            let err = url(bad).expect_err(bad);
            assert!(err.starts_with("line 2, column 14: search_url"), "{bad}: {err}");
        }
        let config = url("HTTP://searx.local:8080/search?q=%s#top").unwrap();
        assert_eq!(
            config.launcher.search_url.as_str(),
            "HTTP://searx.local:8080/search?q=%s#top"
        );
        let default = SearchUrl::try_from(DEFAULT_SEARCH_URL.to_owned()).unwrap();
        assert_eq!(
            default.for_query("a b&c=d/ö~-._"),
            "https://duckduckgo.com/?q=a%20b%26c%3Dd%2F%C3%B6~-._"
        );
        // A `%s` in the query itself is not substituted again.
        assert_eq!(default.for_query("%s"), "https://duckduckgo.com/?q=%25s");
    }

    #[test]
    fn clock_formats_and_their_resolution() {
        for key in ["clock_format", "clock_tooltip_format", "date_format"] {
            for bad in ["%Q", "%H:%M%n%d", "%H%t%M", "%H\n%M", "%"] {
                let text = format!("[panel]\n{key} = {bad:?}\n");
                assert!(error(&text).starts_with("line 2, column "), "{text}");
            }
            let long = format!("[panel]\n{key} = \"{}\"\n", "%H".repeat(33));
            assert!(error(&long).contains("longer than 64 bytes"));
            let fits = format!("[panel]\n{key} = \"{}\"\n", "%H".repeat(32));
            assert!(panel(&fits).is_ok());
        }
        let format = |text: &str| ClockFormat::try_from(text.to_owned()).unwrap();
        for seconds in ["%T", "%H:%M:%S", "%c", "%X", "%r", "%s", "%+", "%H:%M:%S%.3f", "%M %.f"] {
            assert_eq!(format(seconds).resolution(), Resolution::Second, "{seconds}");
        }
        for minutes in ["%H:%M", "%a %d", "%d/%m/%Y", "%R", "%I:%M %p", "100%% %H"] {
            assert_eq!(format(minutes).resolution(), Resolution::Minute, "{minutes}");
        }
        let config = panel("[panel]\nclock_format = \"%a %H:%M\"\nfirst_weekday = \"sunday\"\n").unwrap();
        assert_eq!(config.clock_format.as_str(), "%a %H:%M");
        assert_eq!(config.first_weekday.to_chrono(), chrono::Weekday::Sun);
        assert!(error("[panel]\nfirst_weekday = \"mon\"\n").starts_with("line 2"));
    }

    #[test]
    fn config_paths_expand_the_base_directories() {
        let env = env();
        let path = |text: &str| ConfigPath::try_from(text.to_owned());
        assert_eq!(path("~/walls").unwrap().expand(&env), PathBuf::from("/home/me/walls"));
        assert_eq!(
            path("$XDG_STATE_HOME/f.json").unwrap().expand(&env),
            PathBuf::from("/home/me/.state/f.json")
        );
        assert_eq!(
            path("${XDG_DATA_HOME}/x").unwrap().expand(&env),
            PathBuf::from("/home/me/.data/x")
        );
        assert_eq!(
            path("$XDG_CACHE_HOME/x").unwrap().expand(&env),
            PathBuf::from("/home/me/.cache/x")
        );
        assert_eq!(path("$HOME/100%").unwrap().expand(&env), PathBuf::from("/home/me/100%"));
        assert_eq!(
            path("/mnt/HDD/Pictures/Wallpapers").unwrap().as_str(),
            "/mnt/HDD/Pictures/Wallpapers"
        );
        assert!(path("$FOO/x").unwrap_err().contains("unknown variable \"$FOO\""));
        assert!(path("walls").unwrap_err().contains("not an absolute path"));
        assert!(path("~walls").unwrap_err().contains("not an absolute path"));
        assert!(path("").is_err());
        // The screenshot path keeps S1's two variables.
        assert!(crate::screenshot::config::PathTemplate::try_from("$XDG_STATE_HOME/a.png".to_owned()).is_err());

        let err = error("[panel.wallpaper]\nfolder = \"$FOO/walls\"\n");
        assert!(err.starts_with("line 2, column 10:"), "{err}");
        assert!(error("[panel.launcher]\nfavourites_file = \"favs.json\"\n").starts_with("line 2"));
        let config = panel("[panel.launcher]\nfavourites_file = \"$XDG_DATA_HOME/favs.json\"\n").unwrap();
        assert_eq!(
            config.launcher.favourites_path(&env),
            PathBuf::from("/home/me/.data/favs.json")
        );
    }

    #[test]
    fn outputs_are_all_or_a_list() {
        assert_eq!(
            panel("[panel]\noutputs = \"all\"\n").unwrap().outputs,
            PanelOutputs::All
        );
        let only = panel("[panel]\noutputs = [\"DP-1\", \"HDMI-A-1\"]\n").unwrap().outputs;
        assert_eq!(only, PanelOutputs::Only(vec!["DP-1".into(), "HDMI-A-1".into()]));
        assert!(only.includes("DP-1") && !only.includes("DP-2") && PanelOutputs::All.includes("DP-2"));
        assert_eq!(only.to_string(), "[\"DP-1\", \"HDMI-A-1\"]");
        let sixteen: Vec<String> = (0..16).map(|n| format!("\"DP-{n}\"")).collect();
        assert!(panel(&format!("[panel]\noutputs = [{}]\n", sixteen.join(", "))).is_ok());
        for bad in [
            "[]".to_owned(),
            format!("[{}, \"DP-99\"]", sixteen.join(", ")),
            "[\"\"]".into(),
            "\"DP-1\"".into(),
            "[1]".into(),
            "true".into(),
        ] {
            let text = format!("[panel]\noutputs = {bad}\n");
            assert!(error(&text).starts_with("line 2, column "), "{text}");
        }
    }

    #[test]
    fn terminals_are_shell_words() {
        let words = |text: &str| shell_words(text).unwrap();
        assert_eq!(words(""), Vec::<String>::new());
        assert_eq!(words("  kitty  "), ["kitty"]);
        assert_eq!(words("foot -e"), ["foot", "-e"]);
        assert_eq!(
            words("'my term' --title \"a \\\"b\\\" $HOME\" x\\ y ''"),
            ["my term", "--title", "a \"b\" $HOME", "x y", ""]
        );
        assert_eq!(words("a\"b\"'c'"), ["abc"]);
        for bad in ["'open", "\"open", "trailing\\"] {
            assert!(shell_words(bad).is_err(), "{bad}");
            assert!(error(&format!("[panel.launcher]\nterminal = {bad:?}\n")).contains("terminal"));
        }
        let config = panel("[panel.launcher]\nterminal = \"kitty --single-instance\"\n").unwrap();
        assert_eq!(config.launcher.terminal.argv(), ["kitty", "--single-instance"]);
        assert_eq!(config.launcher.terminal.to_string(), "kitty --single-instance");
        assert_eq!(TerminalCommand::default().to_string(), DEFAULT_TERMINAL);
        let calculator = panel("[panel.launcher]\ncalculator = \"builtin\"\n")
            .unwrap()
            .launcher
            .calculator;
        assert_eq!(calculator, Calculator::Builtin);
        assert!(error("[panel.launcher]\ncalculator = \"qalculate\"\n").starts_with("line 2"));
    }

    #[test]
    fn unknown_keys_are_refused_in_every_table() {
        for table in [
            "panel",
            "panel.launcher",
            "panel.weather",
            "panel.notifications",
            "panel.clipboard",
            "panel.wallpaper",
            "panel.mixer",
            "panel.tray",
            "panel.network",
            "panel.bluetooth",
            "panel.system_monitor",
        ] {
            let err = error(&format!("[{table}]\nbogus = 1\n"));
            assert!(
                err.starts_with("line 2, column 1: unknown field `bogus`"),
                "{table}: {err}"
            );
        }
        // The drafts' spellings are not the contract's.
        assert!(error("[panel]\nworkspaces = true\n").contains("workspaces"));
        assert!(error("[panel.clipboard]\nmax_entries = 5\n").contains("max_entries"));
        assert!(error("[panel.notifications]\ntoast_min_ms = 4000\n").contains("toast_min_ms"));
    }

    #[test]
    fn a_full_panel_round_trips_through_json_and_describes_every_key() {
        let text = r#"
[general]
panel = true

[panel]
height = 40
font = "Inter"
font_size = 12.5
outputs = ["DP-1"]
workspace_pills = false
clock_format = "%H:%M:%S"
first_weekday = "sunday"
polkit_agent = false
sandbox = false

[panel.launcher]
search_url = "https://www.startpage.com/do/search?q=%s"
favourites_file = "~/favs.json"
terminal = "kitty"
calculator = "off"
currency_rates = false

[panel.weather]
enable = false
place = "Stockholm"
latitude = 59.33
longitude = 18.07
units = "fahrenheit"
refresh_minutes = 30
ip_location = false

[panel.notifications]
enable = false
history_size = 0
history_days = 0
toast_min_seconds = 2.5
toast_max_seconds = 2.5
honour_app_timeout = true
critical_in_dnd = false

[panel.clipboard]
enable = false
persist = false
history_size = 1000
max_item_mib = 1
ignore_apps = []
record_sandboxed = false
persist_max_mib = 0
persist_primary = true

[panel.wallpaper]
enable = false
folder = "/mnt/HDD/Pictures/Wallpapers"
fill = "contain"
transition_ms = 0

[panel.mixer]
max_volume = 150
step = 1

[panel.tray]
enable = false

[panel.network]
enable = false
show_in_bar = "always"
scan_seconds = 0
agent = false
settings_command = "kcmshell6 kcm_networkmanagement"

[panel.bluetooth]
enable = false
show_in_bar = "never"
agent = false
scan_timeout_seconds = 3600
hide_unnamed = true
settings_command = "blueman-manager --tray"

[panel.system_monitor]
gpu = "nvidia"
"#;
        let config = parse(text).unwrap();
        assert!(config.general.panel);
        let json = serde_json::to_value(&config).unwrap();
        let back: crate::config::Config = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back, config);
        assert_eq!(json["panel"]["launcher"]["favourites_file"], "~/favs.json");
        assert_eq!(json["panel"]["outputs"], json!(["DP-1"]));
        assert_eq!(json["panel"]["weather"]["latitude"], 59.33);
        assert_eq!(json["panel"]["wallpaper"]["fill"], "contain");
        assert_eq!(json["panel"]["network"]["show_in_bar"], "always");
        assert_eq!(json["panel"]["network"]["settings_command"], "kcmshell6 kcm_networkmanagement");
        assert_eq!(json["panel"]["bluetooth"]["scan_timeout_seconds"], 3600);

        // One line per table, in the file's order, naming every key of it.
        let lines = config.panel.describe(true, &env());
        let json = serde_json::to_value(PanelConfig::default()).unwrap();
        let tables = [
            "",
            "launcher",
            "weather",
            "notifications",
            "clipboard",
            "wallpaper",
            "mixer",
            "tray",
            "network",
            "bluetooth",
            "system_monitor",
        ];
        assert_eq!(lines.len(), tables.len());
        for (line, table) in lines.iter().zip(tables) {
            let (name, keys) = match table {
                "" => ("panel".to_owned(), json.as_object().unwrap()),
                _ => (format!("panel.{table}"), json[table].as_object().unwrap()),
            };
            assert!(line.starts_with(&format!("{name}: ")), "{line}");
            let mut keys: Vec<&str> = keys
                .iter()
                .filter(|(_, value)| !value.is_object())
                .map(|(key, _)| key.as_str())
                .collect();
            if table == "weather" {
                keys.extend(["latitude", "longitude"]);
            }
            for key in keys {
                assert!(line.contains(&format!(" {key}=")), "{name} lacks {key}: {line}");
            }
        }
        assert!(
            lines[0].starts_with("panel: position=bottom height=40 floating=true margin=8 radius=decorations visibility=always reactive_maximized=true reactive_duration_ms=180 autohide_delay_ms=400 autohide_hot_zone_px=2 font=\"Inter\""),
            "{}",
            lines[0]
        );
        assert!(
            lines[1].contains("favourites_file=/home/me/favs.json terminal=kitty"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].contains("place=\"Stockholm\" latitude=59.33 longitude=18.07"),
            "{}",
            lines[2]
        );
        assert!(
            lines[5].contains("folder=/mnt/HDD/Pictures/Wallpapers fill=contain"),
            "{}",
            lines[5]
        );

        let off = PanelConfig::default().describe(false, &env());
        assert!(off[0].starts_with("panel: off (the [panel] keys apply when panel = true) position=bottom"));
        assert!(
            off[1].contains("favourites_file=/home/me/.state/skarn/panel/favourites.json terminal=xdg-terminal-exec"),
            "{}",
            off[1]
        );
        assert!(
            off[2].contains("place=(IP lookup) latitude=unset longitude=unset"),
            "{}",
            off[2]
        );
        assert!(off[5].contains("folder=/data/Bilder/Wallpapers"), "{}", off[5]);
    }

    fn example() -> Config {
        parse(include_str!("../../config.example.toml")).unwrap()
    }

    #[test]
    fn the_example_tells_the_helpers_what_04_says() {
        let config = example();
        let helper = config.panel.helper_config(&config.lock, &config.decorations, &env());
        assert_eq!(
            helper,
            proto::PanelHelperConfig {
                favourites_file: "/home/me/.state/skarn/panel/favourites.json".into(),
                calculator: proto::CalcMode::Auto,
                currency_rates: true,
                weather: Some(proto::WeatherSettings {
                    place: None,
                    coordinates: None,
                    units: proto::TemperatureUnits::Celsius,
                    refresh_minutes: 15,
                    ip_location: true,
                }),
                notifications: Some(proto::NotificationSettings {
                    history_size: 200,
                    history_days: 7,
                }),
                clipboard: Some(proto::ClipboardSettings {
                    history_size: 500,
                    max_item_bytes: 32 * 1024 * 1024,
                    persist: true,
                    record_sandboxed: true,
                }),
                wallpaper_folder: "/data/Bilder/Wallpapers".into(),
                tray: true,
                gpu: proto::GpuSource::Auto,
                sandbox: true,
                icon_theme: String::new(),
                lock_on_sleep: true,
                lock_on_logind_request: true,
                network: Some(proto::NetworkSettings {
                    scan_seconds: 10,
                    agent: true,
                }),
                bluetooth: Some(proto::BluetoothSettings {
                    agent: true,
                    scan_timeout_seconds: 600,
                }),
            }
        );
        assert_eq!(
            config.panel.auth_config(&config.lock, &env()),
            proto::AuthHelperConfig {
                pam_service: "skarn-lock".into(),
                pam_config_dir: None,
                polkit_agent: true,
            }
        );
    }

    /// A config with every helper-facing key away from its default.
    fn everything_set() -> Config {
        parse(
            r#"
[general]
panel = false

[decorations]
icon_theme = " Papirus-Dark "

[lock]
pam_service = "login"
pam_config_dir = "$XDG_DATA_HOME/pam"
lock_on_sleep = false
lock_on_logind_request = false

[panel]
polkit_agent = false
sandbox = false

[panel.launcher]
favourites_file = "~/favs.json"
calculator = "builtin"
currency_rates = false

[panel.weather]
place = " Stockholm "
latitude = 59.33
longitude = 18.07
units = "fahrenheit"
refresh_minutes = 30
ip_location = false

[panel.notifications]
history_size = 0
history_days = 365

[panel.clipboard]
persist = false
history_size = 1000
max_item_mib = 256
record_sandboxed = false

[panel.wallpaper]
folder = "/mnt/HDD/Pictures/Wallpapers"

[panel.tray]
enable = false

[panel.network]
scan_seconds = 30
agent = false

[panel.bluetooth]
agent = false
scan_timeout_seconds = 0

[panel.system_monitor]
gpu = "nvidia"
"#,
        )
        .unwrap()
    }

    #[test]
    fn every_helper_key_reaches_its_field() {
        let config = everything_set();
        let helper = config.panel.helper_config(&config.lock, &config.decorations, &env());
        assert_eq!(helper.favourites_file, PathBuf::from("/home/me/favs.json"));
        assert_eq!(helper.calculator, proto::CalcMode::Builtin);
        assert!(!helper.currency_rates);
        assert_eq!(
            helper.weather,
            Some(proto::WeatherSettings {
                place: Some("Stockholm".into()),
                coordinates: Some((59.33, 18.07)),
                units: proto::TemperatureUnits::Fahrenheit,
                refresh_minutes: 30,
                ip_location: false,
            })
        );
        assert_eq!(
            helper.notifications,
            Some(proto::NotificationSettings {
                history_size: 0,
                history_days: 365,
            })
        );
        assert_eq!(
            helper.clipboard,
            Some(proto::ClipboardSettings {
                history_size: 1000,
                max_item_bytes: 256 << 20,
                persist: false,
                record_sandboxed: false,
            })
        );
        assert_eq!(helper.wallpaper_folder, PathBuf::from("/mnt/HDD/Pictures/Wallpapers"));
        assert!(!helper.tray);
        assert_eq!(helper.gpu, proto::GpuSource::Nvidia);
        assert!(!helper.sandbox);
        assert_eq!(helper.icon_theme, "Papirus-Dark");
        assert!(!helper.lock_on_sleep && !helper.lock_on_logind_request);
        assert_eq!(
            helper.network,
            Some(proto::NetworkSettings {
                scan_seconds: 30,
                agent: false,
            })
        );
        assert_eq!(
            helper.bluetooth,
            Some(proto::BluetoothSettings {
                agent: false,
                scan_timeout_seconds: 0,
            })
        );
        assert_eq!(
            config.panel.auth_config(&config.lock, &env()),
            proto::AuthHelperConfig {
                pam_service: "login".into(),
                pam_config_dir: Some("/home/me/.data/pam".into()),
                polkit_agent: false,
            }
        );

        // A service switched off is `None`, and the other calculators map one to one.
        let off = parse(
            "[panel.weather]\nenable = false\n[panel.notifications]\nenable = false\n\
             [panel.clipboard]\nenable = false\n[panel.network]\nenable = false\n\
             [panel.bluetooth]\nenable = false\n",
        )
        .unwrap();
        let helper = off.panel.helper_config(&off.lock, &off.decorations, &env());
        assert_eq!(
            (helper.weather, helper.notifications, helper.clipboard),
            (None, None, None)
        );
        assert_eq!((helper.network, helper.bluetooth), (None, None), "enable = false starts nothing");
        for (calculator, mode) in [
            (Calculator::Auto, proto::CalcMode::Auto),
            (Calculator::Qalc, proto::CalcMode::Qalc),
            (Calculator::Builtin, proto::CalcMode::Builtin),
            (Calculator::Off, proto::CalcMode::Off),
        ] {
            assert_eq!(proto::CalcMode::from(calculator), mode);
        }
        for (gpu, source) in [
            (GpuSource::Auto, proto::GpuSource::Auto),
            (GpuSource::Nvidia, proto::GpuSource::Nvidia),
            (GpuSource::Amd, proto::GpuSource::Amd),
            (GpuSource::None, proto::GpuSource::None),
        ] {
            assert_eq!(proto::GpuSource::from(gpu), source);
        }
    }

    #[test]
    fn both_configs_round_trip_through_postcard_and_are_valid() {
        use skarn_panel_proto::{wire, Validate};

        for config in [example(), everything_set()] {
            let helper = config.panel.helper_config(&config.lock, &config.decorations, &env());
            let auth = config.panel.auth_config(&config.lock, &env());
            helper.validate().unwrap();
            auth.validate().unwrap();
            let bytes = wire::encode(&helper).unwrap();
            assert_eq!(wire::decode::<proto::PanelHelperConfig>(&bytes).unwrap(), helper);
            let bytes = wire::encode(&auth).unwrap();
            assert_eq!(wire::decode::<proto::AuthHelperConfig>(&bytes).unwrap(), auth);
        }
    }

    #[test]
    fn each_fill_maps_to_its_wire_value() {
        use skarn_panel_proto::panel::WallpaperFill as Wire;

        for (text, wire) in [
            ("cover", Wire::Cover),
            ("contain", Wire::Contain),
            ("stretch", Wire::Stretch),
        ] {
            let fill = panel(&format!("[panel.wallpaper]\nfill = {text:?}\n"))
                .unwrap()
                .wallpaper
                .fill;
            assert_eq!(Wire::from(fill), wire, "{text}");
        }
    }

    /// `config` with the keys at `changes` (dotted paths into its JSON form) set.
    fn changed(config: &Config, changes: &[(&str, serde_json::Value)]) -> Config {
        let mut json = serde_json::to_value(config).unwrap();
        for (path, value) in changes {
            let mut node = &mut json;
            for key in path.split('.') {
                let table = node.as_object_mut().unwrap_or_else(|| panic!("{path}"));
                node = table.entry(key).or_insert(serde_json::Value::Null);
            }
            *node = value.clone();
        }
        serde_json::from_value(json).unwrap_or_else(|err| panic!("{changes:?}: {err}"))
    }

    #[test]
    fn a_change_of_each_key_lands_in_its_class() {
        let base = Config::without_panel();
        assert!(PanelConfigDiff::between(&base, &base, &env()).is_empty());
        assert!(PanelConfigDiff::between(&example(), &example(), &env()).is_empty());

        // (the keys set, the one class that must change).
        let cases: &[(&[(&str, serde_json::Value)], &str)] = &[
            (&[("general.panel", json!(true))], "enabled"),
            (&[("panel.position", json!("left"))], "layout"),
            (&[("panel.height", json!(40))], "layout"),
            (&[("panel.floating", json!(false))], "layout"),
            (&[("panel.margin", json!(12))], "layout"),
            (&[("panel.radius", json!(6))], "layout"),
            (&[("panel.visibility", json!("dodge"))], "layout"),
            (&[("panel.reactive_maximized", json!(false))], "layout"),
            (&[("panel.reactive_duration_ms", json!(0))], "layout"),
            (&[("panel.autohide_delay_ms", json!(0))], "layout"),
            (&[("panel.autohide_hot_zone_px", json!(4))], "layout"),
            (&[("panel.font", json!("Inter"))], "layout"),
            (&[("panel.font_size", json!(12.0))], "layout"),
            (&[("panel.outputs", json!(["DP-1"]))], "layout"),
            (&[("panel.workspace_pills", json!(false))], "layout"),
            (&[("panel.wallpaper.enable", json!(false))], "layout"),
            (&[("panel.clock_format", json!("%H.%M"))], "clock"),
            (&[("panel.clock_tooltip_format", json!("%T"))], "clock"),
            (&[("panel.date_format", json!("%F"))], "clock"),
            (&[("panel.first_weekday", json!("sunday"))], "clock"),
            (
                &[("panel.launcher.search_url", json!("https://example.org/?q=%s"))],
                "launcher",
            ),
            (&[("panel.launcher.terminal", json!("foot"))], "launcher"),
            (&[("panel.notifications.toast_min_seconds", json!(2.0))], "components"),
            (&[("panel.notifications.toast_max_seconds", json!(30.0))], "components"),
            (&[("panel.notifications.honour_app_timeout", json!(true))], "components"),
            (&[("panel.notifications.critical_in_dnd", json!(false))], "components"),
            (&[("panel.mixer.max_volume", json!(150))], "components"),
            (&[("panel.mixer.step", json!(1))], "components"),
            (&[("panel.wallpaper.fill", json!("stretch"))], "components"),
            (&[("panel.wallpaper.transition_ms", json!(0))], "components"),
            (&[("panel.clipboard.ignore_apps", json!([]))], "components"),
            (&[("panel.clipboard.persist_max_mib", json!(0))], "components"),
            (&[("panel.clipboard.persist_primary", json!(true))], "components"),
            (&[("panel.effects.popups.blur", json!(true))], "effects"),
            (&[("panel.effects.bar.opacity", json!(0.9))], "effects"),
            (&[("idle.lock_after", json!(0))], "idle"),
            (&[("idle.screen_off_after", json!(60))], "idle"),
            (&[("panel.sandbox", json!(false))], "helper"),
            (&[("panel.launcher.favourites_file", json!("/tmp/favs.json"))], "helper"),
            (&[("panel.launcher.calculator", json!("qalc"))], "helper"),
            (&[("panel.launcher.currency_rates", json!(false))], "helper"),
            (&[("panel.weather.enable", json!(false))], "helper"),
            (&[("panel.weather.place", json!("Oslo"))], "helper"),
            (
                &[
                    ("panel.weather.latitude", json!(59.9)),
                    ("panel.weather.longitude", json!(10.7)),
                ],
                "helper",
            ),
            (&[("panel.weather.units", json!("fahrenheit"))], "helper"),
            (&[("panel.weather.refresh_minutes", json!(60))], "helper"),
            (&[("panel.weather.ip_location", json!(false))], "helper"),
            (&[("panel.notifications.enable", json!(false))], "helper"),
            (&[("panel.notifications.history_size", json!(10))], "helper"),
            (&[("panel.notifications.history_days", json!(1))], "helper"),
            (&[("panel.clipboard.enable", json!(false))], "helper"),
            (&[("panel.clipboard.persist", json!(false))], "helper"),
            (&[("panel.clipboard.history_size", json!(10))], "helper"),
            (&[("panel.clipboard.max_item_mib", json!(1))], "helper"),
            (&[("panel.clipboard.record_sandboxed", json!(false))], "helper"),
            (&[("panel.wallpaper.folder", json!("/w"))], "helper"),
            (&[("panel.tray.enable", json!(false))], "helper"),
            (&[("panel.system_monitor.gpu", json!("amd"))], "helper"),
            // The two buttons come and go with the bar's items, and the helper stops or starts the
            // service: `enable` is two classes.
            (&[("panel.network.enable", json!(false))], "layout+helper"),
            (&[("panel.network.show_in_bar", json!("never"))], "layout"),
            (&[("panel.network.scan_seconds", json!(30))], "helper"),
            (&[("panel.network.agent", json!(false))], "helper"),
            (&[("panel.network.settings_command", json!("nm-connection-editor --type=wifi"))], "components"),
            (&[("panel.bluetooth.enable", json!(false))], "layout+helper"),
            (&[("panel.bluetooth.show_in_bar", json!("always"))], "layout"),
            (&[("panel.bluetooth.agent", json!(false))], "helper"),
            (&[("panel.bluetooth.scan_timeout_seconds", json!(120))], "helper"),
            (&[("panel.bluetooth.hide_unnamed", json!(true))], "components"),
            (&[("panel.bluetooth.settings_command", json!("blueman-manager"))], "components"),
            (&[("decorations.icon_theme", json!("Papirus"))], "helper"),
            (&[("lock.lock_on_sleep", json!(false))], "helper"),
            (&[("lock.lock_on_logind_request", json!(false))], "helper"),
            (&[("panel.polkit_agent", json!(false))], "auth"),
            (&[("lock.pam_service", json!("login"))], "auth"),
            (&[("lock.pam_config_dir", json!("/etc/skarn/pam"))], "auth"),
        ];
        for (changes, class) in cases {
            let diff = PanelConfigDiff::between(&base, &changed(&base, changes), &env());
            assert_eq!(diff.names().join("+"), *class, "{changes:?}");
        }

        // Every key of `[panel]` is one of the cases (so a new key needs a class).
        fn leaves(prefix: &str, value: &serde_json::Value, out: &mut Vec<String>) {
            match value.as_object() {
                Some(table) => table
                    .iter()
                    .for_each(|(key, value)| leaves(&format!("{prefix}.{key}"), value, out)),
                None => out.push(prefix.to_owned()),
            }
        }
        let mut keys = Vec::new();
        leaves("panel", &serde_json::to_value(&base.panel).unwrap(), &mut keys);
        for key in keys.iter() {
            assert!(
                cases
                    .iter()
                    .any(|(changes, _)| changes.iter().any(|(path, _)| path == key)),
                "{key} has no class"
            );
        }

        // Every panel colour is the theme's; the titlebars', `[idle]`'s wake rules and the
        // external lock's colour are nobody's here.
        let decorations = serde_json::to_value(&base.decorations).unwrap();
        for key in decorations.as_object().unwrap().keys() {
            let path = format!("decorations.{key}");
            let value = match key.as_str() {
                "icon_theme" => continue,
                "titlebar_height" | "border_width" | "resize_handle_width" | "corner_radius" => json!(3),
                "font_size" => json!(20.0),
                "bold" => json!(true),
                "font" => json!("Inter"),
                _ => json!("#123456"),
            };
            let diff = PanelConfigDiff::between(&base, &changed(&base, &[(&path, value)]), &env());
            let theirs = key == "accent" || key.starts_with("panel_");
            assert_eq!(diff.names(), if theirs { vec!["theme"] } else { vec![] }, "{key}");
        }
        for (path, value) in [("idle.wake_on_key", json!(false)), ("lock.color", json!("#ff0000"))] {
            assert!(
                PanelConfigDiff::between(&base, &changed(&base, &[(path, value)]), &env()).is_empty(),
                "{path}"
            );
        }
    }

    #[test]
    fn the_diff_carries_the_new_helper_configs() {
        let old = Config::without_panel();
        let new = everything_set();
        let diff = PanelConfigDiff::between(&old, &new, &env());
        assert_eq!(
            diff.helper,
            Some(new.panel.helper_config(&new.lock, &new.decorations, &env()))
        );
        assert_eq!(diff.auth, Some(new.panel.auth_config(&new.lock, &env())));
        assert_eq!(diff.enabled, None);
        let on = changed(&new, &[("general.panel", json!(true))]);
        let diff = PanelConfigDiff::between(&new, &on, &env());
        assert_eq!(diff.enabled, Some(true));
        assert_eq!(diff.names(), ["enabled"]);
        assert_eq!(PanelConfigDiff::between(&on, &new, &env()).enabled, Some(false));
    }

    #[test]
    fn a_reload_records_the_panel_and_its_font() {
        use crate::{input::seat_tests::Harness, ui::kit::FontFamily};

        let Some(mut harness) = Harness::new() else { return };
        let state = &mut harness.state;
        let old = Config::without_panel();
        let new = changed(
            &old,
            &[("general.panel", json!(true)), ("panel.font", json!(" Inter "))],
        );
        state.apply_panel_config(&old, &new);
        assert!(state.panel.enabled);
        assert_eq!(state.panel.config, new.panel);
        assert_eq!(
            state.decorations.family_name(FontFamily::Panel).as_deref(),
            Some("Inter")
        );
        state.apply_panel_config(&new, &old);
        assert!(!state.panel.enabled);
        assert_eq!(state.panel.config, old.panel);
        assert_eq!(
            state.decorations.family_name(FontFamily::Panel).as_deref(),
            Some("JetBrainsMono Nerd Font")
        );
    }

    /// Every S2 key of the configuration, as `(table, key)`: `[panel]` and its sub-tables from the
    /// serialised defaults (so a key added to a struct cannot be forgotten here), the two coordinates
    /// the defaults leave out, and the S2 keys of the tables S1 owns.
    fn s2_keys() -> Vec<(String, String)> {
        fn walk(table: &str, value: &serde_json::Value, keys: &mut Vec<(String, String)>) {
            for (key, value) in value.as_object().expect("a table") {
                if value.is_object() {
                    walk(&format!("{table}.{key}"), value, keys);
                } else {
                    keys.push((table.to_owned(), key.clone()));
                }
            }
        }
        let mut keys = Vec::new();
        walk("panel", &serde_json::to_value(PanelConfig::default()).unwrap(), &mut keys);
        keys.push(("panel.weather".into(), "latitude".into()));
        keys.push(("panel.weather".into(), "longitude".into()));
        let decorations = serde_json::to_value(DecorationsConfig::default()).unwrap();
        for key in decorations.as_object().unwrap().keys() {
            if key == "accent" || key.starts_with("panel_") {
                keys.push(("decorations".into(), key.clone()));
            }
        }
        for (table, key) in [
            ("general", "panel"),
            ("idle", "lock_after"),
            ("idle", "screen_off_after"),
            ("idle", "lock_inhibit_fullscreen"),
            ("idle", "lock_inhibit_mpris"),
            ("idle", "screen_off_inhibit_fullscreen"),
            ("idle", "screen_off_inhibit_mpris"),
            ("lock", "pam_service"),
            ("lock", "pam_config_dir"),
            ("lock", "lock_on_sleep"),
            ("lock", "lock_on_logind_request"),
        ] {
            keys.push((table.into(), key.into()));
        }
        keys
    }

    /// The text of `[table]` in `config.example.toml`: from its header line to the next one.
    fn example_table<'a>(example: &'a str, table: &str) -> &'a str {
        let header = format!("\n[{table}]\n");
        let start = example
            .find(&header)
            .unwrap_or_else(|| panic!("config.example.toml has no [{table}]"));
        let body = &example[start + header.len()..];
        &body[..body.find("\n[").unwrap_or(body.len())]
    }

    /// The first-cell code spans of the table rows in `### `[table]`` of `docs/PANEL.md`.
    fn documented_keys<'a>(doc: &'a str, table: &str) -> Vec<&'a str> {
        let heading = format!("\n### `[{table}]`\n");
        let start = doc
            .find(&heading)
            .unwrap_or_else(|| panic!("docs/PANEL.md has no ### `[{table}]`"));
        let body = &doc[start + heading.len()..];
        let body = &body[..body.find("\n#").unwrap_or(body.len())];
        body.lines()
            .filter_map(|line| line.strip_prefix('|'))
            .filter_map(|row| row.split('|').next())
            .filter_map(|cell| cell.split('`').nth(1))
            .collect()
    }

    /// The two documents of the panel state every S2 key: `config.example.toml` has it (set, or
    /// commented out) in its table, and `docs/PANEL.md` a row for it in the table's section, so a
    /// key added to the code without either fails here (contract §2.1, DOC.1).
    #[test]
    fn every_s2_key_is_in_the_example_and_in_the_guide() {
        let example = include_str!("../../config.example.toml");
        let guide = include_str!("../../docs/PANEL.md");
        let mut missing = Vec::new();
        for (table, key) in s2_keys() {
            let text = example_table(example, &table);
            let set = text.lines().any(|line| {
                let line = line.trim_start_matches('#').trim_start();
                line.strip_prefix(key.as_str())
                    .is_some_and(|rest| rest.trim_start().starts_with('='))
            });
            if !set {
                missing.push(format!("config.example.toml [{table}] {key}"));
            }
            if !documented_keys(guide, &table).contains(&key.as_str()) {
                missing.push(format!("docs/PANEL.md ### `[{table}]` {key}"));
            }
        }
        assert!(missing.is_empty(), "S2 keys missing from the documents: {missing:#?}");
    }

    /// The reverse for the guide: a row that names no key of its table is a typo or a key that was
    /// removed. `[idle]`, `[lock]` and `[decorations]` also hold S1 keys, so they are left out of
    /// this direction.
    #[test]
    fn the_guide_lists_no_panel_key_that_does_not_exist() {
        let guide = include_str!("../../docs/PANEL.md");
        let keys = s2_keys();
        let mut tables: Vec<&str> = keys
            .iter()
            .map(|(table, _)| table.as_str())
            .filter(|table| table.starts_with("panel") || *table == "general")
            .collect();
        tables.dedup();
        for table in tables {
            for key in documented_keys(guide, table) {
                assert!(
                    keys.iter().any(|(t, k)| t == table && k == key),
                    "docs/PANEL.md documents [{table}] {key}, which is not an S2 key"
                );
            }
        }
    }
}
