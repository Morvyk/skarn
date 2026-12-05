//! Every string the compositor's dialogs and the sharing indicator show, in one place: English
//! only for now, and the one module a translation would replace. Nothing else in `crate::ui`
//! spells out text a user reads.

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
/// The tile that shares every monitor at once (the all-outputs source).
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

/// What the picker's footer says is selected: the names of the selected tiles in the order
/// they were selected, after how many there are when there are several.
pub fn selection_summary(names: &[&str]) -> String {
    match names {
        [] => "Nothing selected".to_owned(),
        [name] => format!("Selected: {name}"),
        names => format!("{} selected: {}", names.len(), names.join(", ")),
    }
}

// ---- screenshot picker --------------------------------------------------------------------

/// The picker's heading when an application asks for a screenshot.
pub const SCREENSHOT_HEADING: &str = "Take a screenshot";

/// The line under the screenshot picker's heading; `app` is the application's name, when known.
pub fn screenshot_body(app: Option<&str>) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("{app} wants a screenshot. Choose what to capture."),
        None => "An application wants a screenshot. Choose what to capture.".to_owned(),
    }
}

/// The button that takes the screenshot of what is selected.
pub const TAKE_SCREENSHOT: &str = "Take Screenshot";

// ---- colour picker ------------------------------------------------------------------------

/// The colour picker's heading.
pub const COLOR_PICKER_HEADING: &str = "Pick a colour";

/// The line under the colour picker's heading; `app` is the application's name, when known.
pub fn color_picker_body(app: Option<&str>) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("Click anywhere to give {app} the colour under the pointer. Esc cancels."),
        None => "Click anywhere to pick the colour under the pointer. Esc cancels.".to_owned(),
    }
}

// ---- window picker ------------------------------------------------------------------------

/// The window picker's heading (the IPC's `pick-window`).
pub const PICK_WINDOW_HEADING: &str = "Pick a window";

/// The line under the window picker's heading; `app` is the program asking, when known.
pub fn pick_window_body(app: Option<&str>) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("Click a window to show it to {app}. Esc cancels."),
        None => "Click a window to pick it. Esc cancels.".to_owned(),
    }
}

// ---- screenshot editor -------------------------------------------------------------------

/// The screenshot editor's caption when a program asked for the screenshot over the IPC: the
/// user's confirmation in the editor is the consent (03 §15), so the editor names who asks.
pub fn screenshot_for(program: &str) -> String {
    match program.trim() {
        "" => "Screenshot for another program".to_owned(),
        program => format!("Screenshot for {program}"),
    }
}

/// The size label next to the selection: the exported image's size in pixels.
pub fn screenshot_size(width: i32, height: i32) -> String {
    format!("{width} × {height}")
}

// ---- remote control dialog ----------------------------------------------------------------

/// The remote control dialog's heading.
pub const CONSENT_HEADING: &str = "Allow remote control?";

/// The line under the heading; `app` is the application's name, when known.
pub fn consent_body(app: Option<&str>) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("{app} wants to control this computer."),
        None => "An application wants to control this computer.".to_owned(),
    }
}

/// What an application that controls the keyboard may do.
pub const CONSENT_KEYBOARD: &str = "Type on the keyboard, in any window";
/// What an application that controls the pointer may do.
pub const CONSENT_POINTER: &str = "Move the pointer, click and scroll";
/// What an application that controls the touchscreen may do.
pub const CONSENT_TOUCHSCREEN: &str = "Touch the screen";
/// Under the list, a line each: how long it lasts, and when nothing gets through.
pub const CONSENT_NOTE: [&str; 2] = [
    "Lasts until the application stops or you stop sharing.",
    "Nothing gets through while the screen is locked.",
];
/// The button that lets the application control the seat.
pub const CONSENT_ALLOW: &str = "Allow";

// ---- global shortcuts dialog --------------------------------------------------------------

/// The shortcuts dialog's heading: asked to bind, or to change an application's shortcuts;
/// `app` is the application's name, when known.
pub fn shortcuts_heading(app: Option<&str>, configure: bool) -> String {
    match (app.map(str::trim).filter(|app| !app.is_empty()), configure) {
        (Some(app), false) => format!("{app} wants to use global shortcuts"),
        (Some(app), true) => format!("Shortcuts of {app}"),
        (None, false) => "An application wants to use global shortcuts".to_owned(),
        (None, true) => "Shortcuts of an application".to_owned(),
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

/// A shortcut waiting for its new trigger while modifiers are held: the modifiers as a trigger
/// names them, then an ellipsis for the key to come ("Super+Shift+…").
pub fn modifiers_held(logo: bool, ctrl: bool, alt: bool, shift: bool) -> String {
    let held = [(logo, "Super"), (ctrl, "Ctrl"), (alt, "Alt"), (shift, "Shift")];
    let mut text: String = held
        .into_iter()
        .filter(|(held, _)| *held)
        .map(|(_, name)| format!("{name}+"))
        .collect();
    text.push('…');
    text
}

/// A trigger that one of Skarn's own key bindings uses (`action` as the config names it).
pub fn used_by_skarn(action: &str) -> String {
    format!("Used by Skarn: {action}")
}

/// A trigger that switches to virtual terminal `vt`.
pub fn switches_vt(vt: i32) -> String {
    format!("Switches to virtual terminal {vt}")
}

/// A trigger that another application has, for its shortcut `shortcut` (the application's id
/// of it); `app` is the application's name, when known.
pub fn used_by_app(app: Option<&str>, shortcut: &str) -> String {
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => format!("Used by {app}: {shortcut}"),
        None => format!("Used by another application: {shortcut}"),
    }
}

/// A trigger that another shortcut of the same dialog has too; `description` says what that
/// one does.
pub fn also_used_for(description: &str) -> String {
    match description.trim() {
        "" => "Also used for another shortcut".to_owned(),
        description => format!("Also used for {description}"),
    }
}

/// The button that confirms the shortcuts: granting them, or saving changes to them.
pub fn shortcuts_confirm(configure: bool) -> &'static str {
    if configure {
        "Save"
    } else {
        "Allow"
    }
}

// ---- sharing indicator --------------------------------------------------------------------

/// The sharing indicator's label while the screen is captured…
pub const SHARING: &str = "Sharing your screen";
/// …while an application controls the keyboard, the pointer or the touchscreen…
pub const REMOTE_CONTROL: &str = "Remote control is on";
/// …and while both go on.
pub const SHARING_AND_CONTROL: &str = "Sharing your screen, remote control is on";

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
        assert_eq!(selection_summary(&[]), "Nothing selected");
        assert_eq!(selection_summary(&["DELL U2723QE"]), "Selected: DELL U2723QE");
        assert_eq!(
            selection_summary(&["LG ULTRAGEAR", "Inbox — Thunderbird"]),
            "2 selected: LG ULTRAGEAR, Inbox — Thunderbird"
        );
        assert_eq!(
            screenshot_body(Some("GIMP")),
            "GIMP wants a screenshot. Choose what to capture."
        );
        assert!(screenshot_body(None).starts_with("An application wants a screenshot"));
        assert_eq!(
            color_picker_body(Some("Inkscape")),
            "Click anywhere to give Inkscape the colour under the pointer. Esc cancels."
        );
        assert_eq!(
            color_picker_body(Some(" ")),
            "Click anywhere to pick the colour under the pointer. Esc cancels."
        );
        assert_eq!(
            pick_window_body(Some("qs")),
            "Click a window to show it to qs. Esc cancels."
        );
        assert_eq!(pick_window_body(None), "Click a window to pick it. Esc cancels.");
        assert_eq!(
            shortcuts_heading(Some("OBS Studio"), false),
            "OBS Studio wants to use global shortcuts"
        );
        assert_eq!(shortcuts_heading(Some("OBS Studio"), true), "Shortcuts of OBS Studio");
        assert_eq!(
            shortcuts_heading(Some(" "), false),
            "An application wants to use global shortcuts"
        );
        assert_eq!(shortcuts_heading(None, true), "Shortcuts of an application");
        assert_eq!((shortcuts_confirm(false), shortcuts_confirm(true)), ("Allow", "Save"));
        assert_eq!(modifiers_held(true, false, false, true), "Super+Shift+…");
        assert_eq!(modifiers_held(true, true, true, true), "Super+Ctrl+Alt+Shift+…");
        assert_eq!(used_by_skarn("reload-config"), "Used by Skarn: reload-config");
        assert_eq!(switches_vt(2), "Switches to virtual terminal 2");
        assert_eq!(used_by_app(Some("Firefox"), "mute"), "Used by Firefox: mute");
        assert_eq!(used_by_app(None, "mute"), "Used by another application: mute");
        assert_eq!(also_used_for("Toggle stream"), "Also used for Toggle stream");
        assert_eq!(also_used_for(" "), "Also used for another shortcut");
        assert_eq!(screenshot_for("skarn"), "Screenshot for skarn");
        assert_eq!(screenshot_for(" "), "Screenshot for another program");
        assert_eq!(screenshot_size(1202, 902), "1202 × 902");
    }
}
