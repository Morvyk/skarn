//! The keyboard layout: what `[general] keyboard_layout` sets, and what the system says when
//! it is not set.
//!
//! xkbcommon takes five names (rules, model, layout, variant, options — "RMLVO"). Skarn takes
//! them from the configuration first and, for anything left unset, from the same places the
//! rest of the system keeps them, in the order a desktop session would:
//!
//! 1. the `XKB_DEFAULT_*` environment variables (what a session manager exports, and what
//!    xkbcommon itself would fall back to);
//! 2. `/etc/X11/xorg.conf.d/00-keyboard.conf`, which is what `localectl set-x11-keymap`
//!    writes and therefore the canonical answer on a systemd machine;
//! 3. `/etc/default/keyboard` (the Debian/Ubuntu file);
//! 4. `/etc/vconsole.conf`, whose `XKBLAYOUT` accompanies the console `KEYMAP`.
//!
//! The first source that names a layout wins as a whole: mixing a layout from one file with a
//! variant from another produces combinations that do not exist (`se` with `dvorak` from a
//! different keyboard, say). A machine with none of them keeps xkbcommon's own default, which
//! is a US layout.

use std::path::Path;

use tracing::debug;

/// The five xkb names, empty where nothing was found (which is what xkbcommon calls "the
/// default").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XkbSettings {
    /// The rules file (`evdev` unless something says otherwise).
    pub rules: String,
    /// The keyboard model, e.g. `pc105`.
    pub model: String,
    /// Layouts, comma separated: `se`, or `us,se` for two that can be switched between.
    pub layout: String,
    /// Variants, one per layout: `nodeadkeys`.
    pub variant: String,
    /// Options, comma separated: `grp:alt_shift_toggle,caps:escape`.
    pub options: String,
}

impl XkbSettings {
    /// Whether a layout was found at all.
    fn has_layout(&self) -> bool {
        !self.layout.trim().is_empty()
    }

    /// The Smithay/xkbcommon configuration. `options` is `None` rather than `Some("")` when
    /// empty, because an empty string means "no options at all" to xkbcommon while `None`
    /// means "the default ones".
    pub fn xkb_config(&self) -> smithay::input::keyboard::XkbConfig<'_> {
        smithay::input::keyboard::XkbConfig {
            rules: self.rules.as_str(),
            model: self.model.as_str(),
            layout: self.layout.as_str(),
            variant: self.variant.as_str(),
            options: (!self.options.is_empty()).then(|| self.options.clone()),
        }
    }

    /// A one-line description for the log.
    pub fn describe(&self) -> String {
        let value = |name: &str, value: &str| {
            if value.is_empty() {
                format!("{name}=(default)")
            } else {
                format!("{name}={value}")
            }
        };
        [
            value("layout", &self.layout),
            value("variant", &self.variant),
            value("model", &self.model),
            value("options", &self.options),
        ]
        .join(" ")
    }
}

/// The value of `key` in a `KEY=value` file (`/etc/vconsole.conf`, `/etc/default/keyboard`),
/// with surrounding quotes removed. Comments and other keys are ignored.
fn shell_assignment(text: &str, key: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name.trim() == key).then(|| value.trim().trim_matches(['"', '\'']).to_owned())
        })
}

/// The value of an X configuration `Option "Name" "value"` line.
fn xorg_option(text: &str, name: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let rest = line.strip_prefix("Option")?.trim_start();
            let mut parts = rest.split('"').skip(1);
            let key = parts.next()?;
            let value = parts.nth(1)?;
            (key.eq_ignore_ascii_case(name)).then(|| value.to_owned())
        })
}

/// Reads the settings out of a `KEY=value` file's contents.
fn from_shell_file(text: &str) -> XkbSettings {
    let get = |key: &str| shell_assignment(text, key).unwrap_or_default();
    XkbSettings {
        rules: get("XKBRULES"),
        model: get("XKBMODEL"),
        layout: get("XKBLAYOUT"),
        variant: get("XKBVARIANT"),
        options: get("XKBOPTIONS"),
    }
}

/// Reads the settings out of an `xorg.conf.d` snippet's contents.
fn from_xorg_file(text: &str) -> XkbSettings {
    let get = |name: &str| xorg_option(text, name).unwrap_or_default();
    XkbSettings {
        rules: get("XkbRules"),
        model: get("XkbModel"),
        layout: get("XkbLayout"),
        variant: get("XkbVariant"),
        options: get("XkbOptions"),
    }
}

/// The settings the `XKB_DEFAULT_*` environment variables describe.
fn from_env() -> XkbSettings {
    let get = |name: &str| std::env::var(name).unwrap_or_default();
    XkbSettings {
        rules: get("XKB_DEFAULT_RULES"),
        model: get("XKB_DEFAULT_MODEL"),
        layout: get("XKB_DEFAULT_LAYOUT"),
        variant: get("XKB_DEFAULT_VARIANT"),
        options: get("XKB_DEFAULT_OPTIONS"),
    }
}

/// Where a detected layout came from, for the log.
const SOURCES: [(&str, &str); 3] = [
    ("/etc/X11/xorg.conf.d/00-keyboard.conf", "xorg"),
    ("/etc/default/keyboard", "shell"),
    ("/etc/vconsole.conf", "shell"),
];

/// The system's keyboard layout, or an empty [`XkbSettings`] when nothing names one.
pub fn detect() -> XkbSettings {
    let env = from_env();
    if env.has_layout() {
        debug!(source = "environment", layout = env.layout, "keyboard layout detected");
        return env;
    }
    for (path, format) in SOURCES {
        let Ok(text) = std::fs::read_to_string(Path::new(path)) else {
            continue;
        };
        let settings = match format {
            "xorg" => from_xorg_file(&text),
            _ => from_shell_file(&text),
        };
        if settings.has_layout() {
            debug!(source = path, layout = settings.layout, "keyboard layout detected");
            return settings;
        }
    }
    debug!("no keyboard layout configured on this system; using the xkb default");
    XkbSettings::default()
}

/// The settings to use: everything `[general]` sets, and the detected system layout for the
/// rest. A configured layout brings its own variant, model and options with it, so a
/// half-configured keyboard is not completed from the system's (possibly unrelated) one.
pub fn settings(general: &super::GeneralConfig) -> XkbSettings {
    let configured = XkbSettings {
        rules: general.keyboard_rules.clone().unwrap_or_default(),
        model: general.keyboard_model.clone().unwrap_or_default(),
        layout: general.keyboard_layout.clone().unwrap_or_default(),
        variant: general.keyboard_variant.clone().unwrap_or_default(),
        options: general.keyboard_options.clone().unwrap_or_default(),
    };
    if configured.has_layout() {
        configured
    } else {
        detect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_shell_style_keyboard_file() {
        let settings = from_shell_file(
            r#"# KEYBOARD CONFIGURATION FILE
XKBMODEL="pc105"
XKBLAYOUT="se"
XKBVARIANT=""
XKBOPTIONS="caps:escape"
BACKSPACE="guess"
"#,
        );
        assert_eq!(settings.layout, "se");
        assert_eq!(settings.model, "pc105");
        assert_eq!(settings.variant, "");
        assert_eq!(settings.options, "caps:escape");
        assert!(settings.has_layout());

        // /etc/vconsole.conf is the same shape without the quotes.
        let vconsole = from_shell_file("KEYMAP=sv-latin1\nXKBLAYOUT=se\nXKBMODEL=pc105\n");
        assert_eq!(vconsole.layout, "se");
        assert_eq!(vconsole.model, "pc105");

        // A console-only file names no xkb layout, so detection has to move on.
        assert!(!from_shell_file("KEYMAP=sv-latin1\n").has_layout());
        // A commented-out setting is not one.
        assert!(!from_shell_file("#XKBLAYOUT=de\n").has_layout());
    }

    #[test]
    fn reads_an_xorg_snippet() {
        let settings = from_xorg_file(
            r#"# Written by systemd-localed, do not edit.
Section "InputClass"
        Identifier "system-keyboard"
        MatchIsKeyboard "on"
        Option "XkbLayout" "us,se"
        Option "XkbVariant" ""
        Option "XkbOptions" "grp:alt_shift_toggle"
EndSection
"#,
        );
        assert_eq!(settings.layout, "us,se");
        assert_eq!(settings.options, "grp:alt_shift_toggle");
        assert_eq!(settings.model, "");
        assert!(from_xorg_file("Section \"InputClass\"\nEndSection\n").layout.is_empty());
    }

    #[test]
    fn the_config_wins_and_brings_its_own_variant() {
        let general = super::super::GeneralConfig {
            keyboard_layout: Some("se".to_owned()),
            ..Default::default()
        };
        let settings = settings(&general);
        assert_eq!(settings.layout, "se");
        // Not filled in from whatever this machine happens to have configured.
        assert_eq!(settings.variant, "");
        assert_eq!(settings.xkb_config().layout, "se");
        assert!(settings.xkb_config().options.is_none(), "empty options are the default ones");

        let with_options = XkbSettings {
            options: "caps:escape".to_owned(),
            ..settings
        };
        assert_eq!(with_options.xkb_config().options.as_deref(), Some("caps:escape"));
        assert!(with_options.describe().contains("layout=se"));
        assert!(XkbSettings::default().describe().contains("layout=(default)"));
    }
}
