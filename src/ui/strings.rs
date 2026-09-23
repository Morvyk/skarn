//! Every string the compositor's dialogs show, in one place: English only for now, and the
//! one module a translation would replace. Nothing else in `crate::ui` spells out text a user
//! reads.

/// The button that closes a dialog without an answer.
pub const CANCEL: &str = "Cancel";

// ---- screencast picker --------------------------------------------------------------------

/// The picker's heading, by what may be shared.
pub fn picker_heading(screens: bool, windows: bool) -> &'static str {
    match (screens, windows) {
        (true, false) => "Share your screen",
        (false, true) => "Share a window",
        _ => "Share your screen or a window",
    }
}

/// The line under the picker's heading; `app` is the application's name, when known.
pub fn picker_body(app: Option<&str>) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("{app} wants to share the contents of your screen. Choose what to share."),
        None => "An application wants to share the contents of your screen. Choose what to share.".to_owned(),
    }
}

/// The section of monitor tiles.
pub const SCREENS: &str = "Screens";
/// The section of window tiles.
pub const WINDOWS: &str = "Windows";
/// The tile that shares every monitor at once (the workspace).
pub const ALL_MONITORS: &str = "All monitors";

/// What the "All monitors" tile lists: the monitors' connector names.
pub fn all_monitors_detail<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names.into_iter().collect::<Vec<_>>().join(" + ")
}

/// A monitor tile's second line: connector, mode and scale ("DP-1 · 3840×2160 · 150%").
pub fn output_detail(name: &str, width: i32, height: i32, scale: f64) -> String {
    format!("{name} · {width}×{height} · {}%", (scale * 100.0).round() as i64)
}

/// A laptop's own screen, when its panel does not say what it is called.
pub const BUILT_IN_DISPLAY: &str = "Built-in display";
/// What the window section shows when windows may be shared but none is open.
pub const NO_WINDOWS: &str = "No windows are open.";
/// A window tile's title when neither the window nor its application has a name.
pub const UNTITLED: &str = "Untitled window";

/// The switch that puts the pointer into the shared picture.
pub const SHOW_CURSOR: &str = "Show cursor";
/// The switch that lets the application share the same thing again without asking.
pub const REMEMBER: &str = "Remember this selection";
/// The same switch when the application asks to remember only while it runs.
pub const REMEMBER_WHILE_RUNNING: &str = "Remember while the app runs";
/// The button that shares what is selected.
pub const SHARE: &str = "Share";

// ---- global shortcuts dialog --------------------------------------------------------------

/// The shortcuts dialog's heading: asked to bind, or to change an application's shortcuts.
pub fn shortcuts_heading(app: &str, configure: bool) -> String {
    if configure {
        format!("Shortcuts of {app}")
    } else {
        format!("{app} wants to use global shortcuts")
    }
}

/// The line under the shortcuts dialog's heading.
pub const SHORTCUTS_BODY: &str = "They work in every application. Select a shortcut to change it.";
/// The marker of a shortcut the application asks for for the first time.
pub const NEW: &str = "New";
/// A shortcut without a trigger.
pub const NOT_ASSIGNED: &str = "Not assigned";
/// A shortcut waiting for its new trigger.
pub const PRESS_SHORTCUT: &str = "Press a shortcut…";
/// Why a trigger without a modifier is refused.
pub const ADD_MODIFIER: &str = "Add Super, Ctrl or Alt";

/// A trigger that one of Skarn's own key bindings uses (`action` as the config names it).
pub fn used_by_skarn(action: &str) -> String {
    format!("Used by Skarn: {action}")
}

/// The button that confirms the shortcuts: granting them, or saving changes to them.
pub fn shortcuts_confirm(configure: bool) -> &'static str {
    if configure {
        "Save"
    } else {
        "Allow"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_read_well() {
        assert_eq!(picker_heading(true, false), "Share your screen");
        assert_eq!(picker_heading(false, true), "Share a window");
        assert_eq!(picker_heading(true, true), "Share your screen or a window");
        assert_eq!(
            picker_body(Some("Firefox")),
            "Firefox wants to share the contents of your screen. Choose what to share."
        );
        assert!(picker_body(Some("  ")).starts_with("An application wants"));
        assert!(picker_body(None).starts_with("An application wants"));
        assert_eq!(output_detail("DP-1", 3840, 2160, 1.5), "DP-1 · 3840×2160 · 150%");
        assert_eq!(output_detail("eDP-1", 2880, 1800, 1.75), "eDP-1 · 2880×1800 · 175%");
        assert_eq!(all_monitors_detail(["DP-1", "HDMI-A-1"]), "DP-1 + HDMI-A-1");
        assert_eq!(
            shortcuts_heading("OBS Studio", false),
            "OBS Studio wants to use global shortcuts"
        );
        assert_eq!(shortcuts_heading("OBS Studio", true), "Shortcuts of OBS Studio");
        assert_eq!((shortcuts_confirm(false), shortcuts_confirm(true)), ("Allow", "Save"));
        assert_eq!(used_by_skarn("reload-config"), "Used by Skarn: reload-config");
    }
}
