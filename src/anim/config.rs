//! `[animations]`: the master switch, the speed, and the timing of each kind of animation.
//!
//! The conventions of the other tables hold: `deny_unknown_fields`, an out-of-range number is an
//! error naming the key, and every type serialises as it is read (the settings drift test and
//! `config-get` round-trip the defaults). A kind (`window_open`, ...) is written as a bool
//! (`window_open = false`) or as a table (`window_open = { duration_ms = 120, curve = "linear" }`);
//! keys a table leaves out keep the kind's defaults.

use std::time::Duration;

use serde::{
    de::{self, Deserializer},
    Deserialize, Serialize, Serializer,
};

use super::engine::Curve;

/// The longest an animation may be told to take.
pub const MAX_DURATION_MS: u32 = 5000;

/// The kinds of animation, each with its own timing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A window appears.
    Open,
    /// A window goes away.
    Close,
    /// An output shows another workspace.
    Workspace,
    /// A window is minimized to the panel, or restored from it.
    Minimize,
    /// A window is maximized, unmaximized, made fullscreen or taken out of it.
    Maximize,
    /// A popup or menu appears.
    Popup,
}

/// The timing of one kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct KindConfig {
    /// Whether the kind is animated at all.
    pub enabled: bool,
    /// How long it takes at `speed = 1`, in milliseconds (0 .. 5000; 0 is instant).
    pub duration_ms: u32,
    /// How it eases.
    pub curve: Curve,
}

impl KindConfig {
    const fn new(duration_ms: u32, curve: Curve) -> KindConfig {
        KindConfig {
            enabled: true,
            duration_ms,
            curve,
        }
    }
}

/// What a kind may be written as.
#[derive(Deserialize)]
#[serde(untagged)]
enum Written {
    Switch(bool),
    Table(Table),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    enabled: Option<bool>,
    duration_ms: Option<u32>,
    curve: Option<Curve>,
}

fn kind<'de, D: Deserializer<'de>>(deserializer: D, defaults: KindConfig) -> Result<KindConfig, D::Error> {
    match Written::deserialize(deserializer)? {
        Written::Switch(enabled) => Ok(KindConfig { enabled, ..defaults }),
        Written::Table(table) => {
            let duration_ms = table.duration_ms.unwrap_or(defaults.duration_ms);
            if duration_ms > MAX_DURATION_MS {
                return Err(de::Error::custom(format!(
                    "duration_ms {duration_ms} is outside 0 ..= {MAX_DURATION_MS}"
                )));
            }
            Ok(KindConfig {
                enabled: table.enabled.unwrap_or(true),
                duration_ms,
                curve: table.curve.unwrap_or(defaults.curve),
            })
        }
    }
}

const OPEN: KindConfig = KindConfig::new(180, Curve::EaseOut);
const CLOSE: KindConfig = KindConfig::new(140, Curve::EaseOut);
const WORKSPACE: KindConfig = KindConfig::new(260, Curve::EaseOut);
const MINIMIZE: KindConfig = KindConfig::new(220, Curve::EaseOut);
const MAXIMIZE: KindConfig = KindConfig::new(200, Curve::EaseOut);
const POPUP: KindConfig = KindConfig::new(100, Curve::EaseOut);

macro_rules! kind_field {
    ($name:ident, $defaults:expr) => {
        fn $name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<KindConfig, D::Error> {
            kind(deserializer, $defaults)
        }
    };
}

kind_field!(window_open, OPEN);
kind_field!(window_close, CLOSE);
kind_field!(workspace, WORKSPACE);
kind_field!(minimize, MINIMIZE);
kind_field!(maximize, MAXIMIZE);
kind_field!(popup, POPUP);

fn speed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    let value = f32::deserialize(deserializer)?;
    if (0.0..=10.0).contains(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!("speed {value} is outside 0 ..= 10")))
    }
}

/// `f32` as the shortest decimal that reads back to it (`config-get` shows `1.5`, not `1.5000000`).
fn short<S: Serializer>(value: &f32, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(value.to_string().parse().unwrap_or(f64::from(*value)))
}

/// `[animations]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AnimConfig {
    /// The master switch: false makes everything instant.
    pub enabled: bool,
    /// A multiplier on the speed of every animation (2 halves the durations); 0 is instant.
    #[serde(deserialize_with = "speed", serialize_with = "short")]
    pub speed: f32,
    /// A window appears: it fades in and grows from 90 %.
    #[serde(deserialize_with = "window_open")]
    pub window_open: KindConfig,
    /// A window goes away: it fades out and shrinks to 90 %.
    #[serde(deserialize_with = "window_close")]
    pub window_close: KindConfig,
    /// An output shows another workspace: the windows slide sideways.
    #[serde(deserialize_with = "workspace")]
    pub workspace: KindConfig,
    /// Minimizing flies the window to its button on the panel, restoring flies it back.
    #[serde(deserialize_with = "minimize")]
    pub minimize: KindConfig,
    /// Maximize, unmaximize and fullscreen: the window's frame moves to its new place.
    #[serde(deserialize_with = "maximize")]
    pub maximize: KindConfig,
    /// A popup or menu fades in.
    #[serde(deserialize_with = "popup")]
    pub popup: KindConfig,
}

impl Default for AnimConfig {
    fn default() -> Self {
        AnimConfig {
            enabled: true,
            speed: 1.0,
            window_open: OPEN,
            window_close: CLOSE,
            workspace: WORKSPACE,
            minimize: MINIMIZE,
            maximize: MAXIMIZE,
            popup: POPUP,
        }
    }
}

impl AnimConfig {
    /// The settings of `kind`.
    pub fn kind(&self, kind: Kind) -> &KindConfig {
        match kind {
            Kind::Open => &self.window_open,
            Kind::Close => &self.window_close,
            Kind::Workspace => &self.workspace,
            Kind::Minimize => &self.minimize,
            Kind::Maximize => &self.maximize,
            Kind::Popup => &self.popup,
        }
    }

    /// How long and how `kind` animates, or `None` when it is instant: the master switch or the
    /// kind is off, the speed is 0, or the duration is.
    pub fn timing(&self, kind: Kind) -> Option<(Duration, Curve)> {
        let setting = self.kind(kind);
        if !self.enabled || !setting.enabled || self.speed <= 0.0 || setting.duration_ms == 0 {
            return None;
        }
        let duration = Duration::from_secs_f64(f64::from(setting.duration_ms) / 1000.0 / f64::from(self.speed));
        // A speed this high would make the animation shorter than a frame: instant.
        (duration >= Duration::from_millis(1)).then_some((duration, setting.curve))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<AnimConfig, toml::de::Error> {
        toml::from_str(text)
    }

    #[test]
    fn the_defaults_are_the_documented_ones() {
        let config = AnimConfig::default();
        assert!(config.enabled);
        assert_eq!(config.speed, 1.0);
        assert_eq!(config.window_open.duration_ms, 180);
        assert_eq!(config.window_close.duration_ms, 140);
        assert_eq!(config.workspace.duration_ms, 260);
        assert_eq!(config.minimize.duration_ms, 220);
        assert_eq!(config.maximize.duration_ms, 200);
        assert_eq!(parse("").unwrap(), config);
    }

    #[test]
    fn a_kind_is_a_bool_or_a_table_that_keeps_the_other_defaults() {
        let config = parse("window_open = false\nworkspace = { duration_ms = 100 }\nminimize = { curve = \"spring\" }\n").unwrap();
        assert!(!config.window_open.enabled);
        assert_eq!(config.window_open.duration_ms, 180, "a bool keeps the timing");
        assert!(config.workspace.enabled);
        assert_eq!(config.workspace.duration_ms, 100);
        assert_eq!(config.workspace.curve, Curve::EaseOut);
        assert_eq!(config.minimize.curve, Curve::Spring);
        assert_eq!(config.minimize.duration_ms, 220);
        let table = parse("maximize = { enabled = false }").unwrap();
        assert!(!table.maximize.enabled);
        let on = parse("window_close = true").unwrap();
        assert_eq!(on.window_close, CLOSE);
    }

    #[test]
    fn bad_values_are_errors_that_name_the_key() {
        for bad in [
            "speed = -1",
            "speed = 11",
            "window_open = { duration_ms = 5001 }",
            "window_open = { curve = \"bouncy\" }",
            "window_open = { speeed = 3 }",
            "window_open = 3",
            "tpyo = 1",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let message = parse("window_open = { duration_ms = 5001 }").unwrap_err().to_string();
        assert!(message.contains("duration_ms 5001"), "{message}");
    }

    #[test]
    fn it_serialises_as_it_is_read() {
        let config = parse("speed = 1.5\nworkspace = { curve = \"linear\" }\n").unwrap();
        let text = serde_json::to_string(&config).unwrap();
        let back: AnimConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back, config);
        assert!(text.contains("\"speed\":1.5"), "{text}");
    }

    #[test]
    fn timing_is_none_when_anything_makes_it_instant() {
        let mut config = AnimConfig::default();
        assert_eq!(config.timing(Kind::Open), Some((Duration::from_millis(180), Curve::EaseOut)));
        config.speed = 2.0;
        assert_eq!(config.timing(Kind::Open).unwrap().0, Duration::from_millis(90));
        config.speed = 0.0;
        assert_eq!(config.timing(Kind::Open), None);
        config.speed = 1.0;
        config.enabled = false;
        assert_eq!(config.timing(Kind::Workspace), None);
        config.enabled = true;
        config.minimize.enabled = false;
        assert_eq!(config.timing(Kind::Minimize), None);
        config.maximize.duration_ms = 0;
        assert_eq!(config.timing(Kind::Maximize), None);
    }
}
