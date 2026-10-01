//! A `[binds]` value (contract A2): an action, optionally with the bind flags `repeat`,
//! `when-locked` and `when-inhibited` as extra keys of the same table, or `"none"`, which removes
//! a default bind of that chord (contract A33).
//!
//! ```toml
//! "XF86AudioRaiseVolume" = { spawn = "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+", repeat = true }
//! "Super+Shift+E" = { exit = {}, when-locked = true }
//! "Super+Q" = "none"
//! ```
//!
//! The flags are properties of binds, not of actions: [`BindValue`] removes the three keys before
//! the rest of the table is parsed as an [`Action`], so the IPC's one-key rule for actions is
//! untouched and the IPC never accepts them. 01's wrapper form `{ action = …, locked = true }`
//! is not accepted (`action` is no action's name).
//!
//! The synthetic-input actions are IPC only (contract A1): a bind value holding one is an error,
//! so the config reports it with the line and column of the value. Whether a pointer-only action
//! (A34) is allowed depends on the chord, which only the config knows.

use std::fmt;

use serde::de::{self, Deserializer};
use serde::ser::Serializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::action::Action;

/// The bind flags, all off by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct BindFlags {
    /// Repeat the action at the keyboard's repeat delay and rate while the chord is held.
    pub repeat: bool,
    /// Run once when the key is released; incompatible with repeat.
    pub on_release: bool,
    /// Fire while the session is locked (01's `locked`).
    pub when_locked: bool,
    /// Fire while keyboard shortcuts are inhibited (01's `inhibited`).
    pub when_inhibited: bool,
}

impl BindFlags {
    /// The keys, as written next to the action.
    pub const KEYS: [&'static str; 4] = ["repeat", "when-locked", "when-inhibited", "on"];
}

/// What a `[binds]` entry holds.
#[derive(Clone, Debug, PartialEq)]
pub enum BindValue {
    /// Run `action` on the chord.
    Bind { action: Action, flags: BindFlags },
    /// `"none"`: no bind on this chord, not even the default one.
    Unbind,
}

impl BindValue {
    /// The string that unbinds a chord.
    pub const UNBIND: &'static str = "none";

    /// A bind without flags.
    pub fn action(action: Action) -> BindValue {
        BindValue::Bind {
            action,
            flags: BindFlags::default(),
        }
    }

    /// Parses a bind value written in any form (see the module docs).
    pub fn from_value(value: Value) -> Result<BindValue, String> {
        let mut value = value;
        if value.as_str() == Some(BindValue::UNBIND) {
            return Ok(BindValue::Unbind);
        }
        let mut flags = BindFlags::default();
        if let Value::Object(map) = &mut value {
            for key in BindFlags::KEYS {
                let Some(flag) = map.remove(key) else { continue };
                if key == "on" {
                    flags.on_release = match flag.as_str() { Some("press") => false, Some("release") => true, _ => return Err("`on` must be press or release".into()) };
                    continue;
                }
                let on = flag
                    .as_bool()
                    .ok_or_else(|| format!("`{key}` must be true or false, found {flag}"))?;
                match key {
                    "repeat" => flags.repeat = on,
                    "when-locked" => flags.when_locked = on,
                    _ => flags.when_inhibited = on,
                }
            }
            if map.is_empty() {
                return Err("a bind needs an action next to its flags".into());
            }
        }
        if flags.repeat && flags.on_release { return Err("release bindings cannot repeat".into()); }
        let action = Action::from_value(value)?;
        if !action.bindable() {
            return Err(format!("`{}` is an IPC-only action and cannot be bound", action.name()));
        }
        Ok(BindValue::Bind { action, flags })
    }

    /// The written form: the action's canonical table with the flags that are on beside it, or
    /// `"none"`.
    pub fn to_value(&self) -> Value {
        match self {
            BindValue::Unbind => Value::String(BindValue::UNBIND.to_owned()),
            BindValue::Bind { action, flags } => {
                let mut value = action.to_value();
                let map = value.as_object_mut().expect("an action serialises to a table");
                if flags.on_release { map.insert("on".into(), Value::String("release".into())); }
                for (key, on) in [
                    ("repeat", flags.repeat),
                    ("when-locked", flags.when_locked),
                    ("when-inhibited", flags.when_inhibited),
                ] {
                    if on {
                        map.insert(key.to_owned(), Value::Bool(true));
                    }
                }
                value
            }
        }
    }
}

impl Serialize for BindValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_value().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for BindValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<BindValue, D::Error> {
        let value = Value::deserialize(deserializer)?;
        BindValue::from_value(value).map_err(de::Error::custom)
    }
}

impl fmt::Display for BindValue {
    /// The written form as JSON.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_value().to_string())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::action::Command;

    #[test]
    fn release_is_explicit_and_never_repeats() {
        let value = BindValue::from_value(json!({"close-window": {}, "on": "release"})).unwrap();
        assert_eq!(value.to_value()["on"], "release");
        assert_eq!(BindValue::from_value(value.to_value()).unwrap(), value);
        assert_eq!(BindValue::from_value(json!({"close-window": {}, "on": "press"})).unwrap(), BindValue::action(Action::from_value(json!("close-window")).unwrap()));
        assert!(BindValue::from_value(json!({"close-window": {}, "on": "both"})).is_err());
        assert!(BindValue::from_value(json!({"close-window": {}, "on": "release", "repeat": true})).is_err());
    }

    #[test]
    fn flags_are_stripped_and_none_unbinds() {
        let value = BindValue::from_value(json!({"spawn": "wpctl", "repeat": true, "when-locked": true})).unwrap();
        let BindValue::Bind { action, flags } = &value else {
            panic!("{value:?}")
        };
        assert_eq!(*action, Action::spawn(Command::Shell("wpctl".into())));
        assert_eq!(
            *flags,
            BindFlags {
                repeat: true,
                when_locked: true,
                when_inhibited: false,
                on_release: false
            }
        );
        assert_eq!(
            value.to_value(),
            json!({"spawn": {"command": "wpctl"}, "repeat": true, "when-locked": true})
        );
        assert_eq!(BindValue::from_value(value.to_value()).unwrap(), value);

        assert_eq!(BindValue::from_value(json!("none")).unwrap(), BindValue::Unbind);
        assert_eq!(BindValue::Unbind.to_value(), json!("none"));
        assert_eq!(
            BindValue::from_value(json!("exit")).unwrap(),
            BindValue::action(Action::EXIT)
        );
        let exit = BindValue::from_value(json!({"exit": {}, "when-inhibited": false})).unwrap();
        assert_eq!(exit, BindValue::action(Action::EXIT));

        assert!(BindValue::from_value(json!({"repeat": true})).is_err(), "flags alone");
        assert!(BindValue::from_value(json!({"exit": {}, "repeat": "yes"})).is_err());
        assert!(
            BindValue::from_value(json!({"exit": {}, "when_locked": true})).is_err(),
            "kebab-case flags"
        );
        assert!(
            BindValue::from_value(json!({"action": "exit", "locked": true})).is_err(),
            "01's wrapper"
        );
        // The flags are the bind's: an action alone never takes them (the IPC's parser).
        assert!(Action::from_value(json!({"exit": {}, "repeat": true})).is_err());
        assert!(Action::from_value(json!({"exit": {"repeat": true}})).is_err());
        // Synthetic input is IPC only (A1); the pointer-only actions parse here, and the chord
        // decides (A34).
        let err = BindValue::from_value(json!({"key": "a"})).unwrap_err();
        assert!(err.contains("IPC-only"), "{err}");
        assert!(BindValue::from_value(json!("release-input")).is_err());
        assert!(BindValue::from_value(json!("move-window-interactive")).is_ok());
    }
}
