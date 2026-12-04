//! The one field inventory for generated controls, search, defaults and drift tests.
//!
//! `fields.toml` is checked-in metadata, not generated during a build: a new config key
//! must fail the independent compositor coverage test until its control is described.

use serde::Deserialize;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Bool,
    Integer,
    Number,
    String,
    Enum,
    Color,
    Font,
    Path,
    List,
    Map,
    Pattern,
    Chord,
    Union,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub path: Vec<String>,
    pub kind: Kind,
    pub page: String,
    pub label: String,
    pub help: String,
    /// Canonical TOML value, absent for automatic/inherited values.
    pub default: Option<String>,
    /// A valid starter value for optional controls.
    pub sample: String,
    #[serde(default)]
    pub choices: Vec<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub source: String,
    /// Shown behind the page's "Advanced" disclosure (and always in search results): settings
    /// most people never need to touch.
    #[serde(default)]
    pub advanced: bool,
    /// The heading the field is grouped under on its page (`None`: the page's first group).
    #[serde(default)]
    pub section: Option<String>,
}

impl Field {
    pub fn id(&self) -> String {
        self.path.join(".")
    }

    pub fn matches(&self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        [self.id(), self.label.clone(), self.help.clone()]
            .iter()
            .any(|text| text.to_lowercase().contains(&query))
    }

    pub fn key_path(&self) -> crate::document::KeyPath {
        self.path
            .iter()
            .enumerate()
            .map(|(index, part)| {
                if index == 1
                    && matches!(
                        self.path.first().map(String::as_str),
                        Some("window_rule" | "layer_rule" | "panel_rule")
                    )
                {
                    if let Ok(index) = part.parse() {
                        return crate::document::Segment::Index(index);
                    }
                }
                crate::document::Segment::Key(part.clone())
            })
            .collect()
    }

    pub fn dynamic(&self) -> bool {
        self.path.iter().any(|part| part.starts_with('{'))
    }
}

pub const PAGES: &[&str] = &[
    "General",
    "Input",
    "Monitors",
    "Hotkeys",
    "Appearance",
    "Effects",
    "Workspaces",
    "Switcher",
    "Idle & lock",
    "Capture & screenshots",
    "IPC & security",
    "Panel",
    "Advanced",
];

pub const PANEL_KINDS: &[&str] = &[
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

/// The editor catalogue is checked against the IPC action vocabulary.
pub const ACTIONS: &[&str] = &[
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

pub fn fields() -> &'static [Field] {
    static FIELDS: OnceLock<Vec<Field>> = OnceLock::new();
    FIELDS.get_or_init(|| {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Inventory {
            field: Vec<Field>,
        }
        toml_edit::de::from_str::<Inventory>(include_str!("fields.toml"))
            .expect("the checked-in settings inventory is valid")
            .field
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn inventory_is_unambiguous_and_has_help_and_valid_values() {
        let mut keys = BTreeSet::new();
        for field in fields() {
            assert!(keys.insert(field.id()), "duplicate {}", field.id());
            assert!(PAGES.contains(&field.page.as_str()), "{}", field.id());
            assert!(!field.label.is_empty() && !field.help.is_empty() && !field.source.is_empty());
            for value in field.default.iter().chain(std::iter::once(&field.sample)) {
                assert!(
                    value.parse::<toml_edit::Value>().is_ok(),
                    "{}: {value}",
                    field.id()
                );
            }
        }
    }
}
