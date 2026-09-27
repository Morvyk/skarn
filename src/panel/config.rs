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

use crate::screenshot::config::{pieces, PathEnv, Piece, Variables};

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
bounded!(font_size, f32, "font_size", 8.0, 32.0);
bounded!(refresh_minutes, u32, "refresh_minutes", 5, 180);
bounded!(notification_history_size, u32, "history_size", 0, 1000);
bounded!(history_days, u32, "history_days", 0, 365);
bounded!(toast_min_seconds, f32, "toast_min_seconds", 1.0, 60.0);
bounded!(toast_max_seconds, f32, "toast_max_seconds", 1.0, 300.0);
bounded!(clipboard_history_size, u32, "history_size", 1, 1000);
bounded!(max_item_mib, u32, "max_item_mib", 1, 256);
bounded!(transition_ms, u32, "transition_ms", 0, 2000);
bounded!(max_volume, u32, "max_volume", 100, 150);
bounded!(step, u32, "step", 1, 25);

/// `[panel]` (04 §1.2 with contract A3).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    /// Which edge the bar is on: `"bottom"`, the only value S2 accepts.
    pub position: PanelPosition,
    /// The bar's height in logical pixels, 32 ..= 96. Out of range is an error, not clamped: the
    /// reserved zone follows it.
    #[serde(deserialize_with = "height")]
    pub height: u32,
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
    pub system_monitor: SystemMonitorConfig,
}

impl Default for PanelConfig {
    fn default() -> Self {
        PanelConfig {
            position: PanelPosition::Bottom,
            height: 46,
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
            system_monitor: SystemMonitorConfig::default(),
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
                "panel: {off}position={} height={} font={:?} font_size={} outputs={} workspace_pills={} \
                 clock_format={:?} clock_tooltip_format={:?} date_format={:?} first_weekday={} polkit_agent={} \
                 sandbox={}",
                self.position.as_str(),
                self.height,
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
                 record_sandboxed={}",
                clipboard.enable,
                clipboard.persist,
                clipboard.history_size,
                clipboard.max_item_mib,
                clipboard.ignore_apps,
                clipboard.record_sandboxed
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
            format!("panel.system_monitor: gpu={}", self.system_monitor.gpu.as_str()),
        ]
    }
}

/// `[panel] position`. Only the bottom edge in S2 (contract §0.4 lists the others as follow-ups).
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum PanelPosition {
    #[default]
    Bottom,
}

impl PanelPosition {
    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            PanelPosition::Bottom => "bottom",
        }
    }
}

impl TryFrom<String> for PanelPosition {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        match text.as_str() {
            "bottom" => Ok(PanelPosition::Bottom),
            "top" | "left" | "right" => Err(format!(
                "panel position {text:?} is not supported yet (only \"bottom\")"
            )),
            _ => Err(format!("unknown panel position {text:?} (only \"bottom\")")),
        }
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
        assert!(!parse("").unwrap().general.panel, "L1: the panel is off by default");
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            json!({
                "position": "bottom", "height": 46, "font": "JetBrainsMono Nerd Font", "font_size": 13.0,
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
                              "ignore_apps": ["org.keepassxc.KeePassXC"], "record_sandboxed": true},
                "wallpaper": {"enable": true, "folder": "$XDG_PICTURES_DIR/Wallpapers", "fill": "cover",
                              "transition_ms": 400},
                "mixer": {"max_volume": 100, "step": 5},
                "tray": {"enable": true},
                "system_monitor": {"gpu": "auto"}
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
            ("panel.wallpaper", "transition_ms", "0", "2000", "-1", "2001"),
            ("panel.mixer", "max_volume", "100", "150", "99", "151"),
            ("panel.mixer", "step", "1", "25", "0", "26"),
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

    #[test]
    fn only_the_bottom_edge() {
        let err = error("[panel]\nposition = \"top\"\n");
        assert_eq!(
            err,
            "line 2, column 12: panel position \"top\" is not supported yet (only \"bottom\")"
        );
        assert!(error("[panel]\nposition = \"left\"\n").contains("not supported yet"));
        assert!(error("[panel]\nposition = \"middle\"\n").contains("unknown panel position"));
        assert_eq!(
            panel("[panel]\nposition = \"bottom\"\n").unwrap().position,
            PanelPosition::Bottom
        );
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
            lines[0].starts_with("panel: position=bottom height=40 font=\"Inter\""),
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
}
