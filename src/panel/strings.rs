//! Every string the panel shows (03 C29, contract §1.5): British English, in one place, so the
//! wording is reviewed once and a later translation has one file to read.
//!
//! Each component appends its own section (A); the framework's and the bar's come first.

// ---- the framework ------------------------------------------------------------------------

/// The line a component shows where a service it relies on is held by another program (03 C26,
/// 04 PN-31): another notification daemon, another tray watcher, another polkit agent.
pub const HANDLED_ELSEWHERE: &str = "Handled by another program";

// ---- the bar ------------------------------------------------------------------------------

/// A workspace pill's tooltip: "Workspace 3 · 2 windows", "web · 1 window" (03 §6.3).
pub fn pill_tooltip(number: Option<u32>, name: Option<&str>, windows: u32) -> String {
    let what = match (name, number) {
        (Some(name), _) => name.to_owned(),
        (None, Some(number)) => format!("Workspace {number}"),
        (None, None) => "Workspace".to_owned(),
    };
    let count = match windows {
        0 => "no windows".to_owned(),
        1 => "1 window".to_owned(),
        n => format!("{n} windows"),
    };
    format!("{what} · {count}")
}

// ---- the opened apps (CMP.5) ---------------------------------------------------------------

/// The task menu's entry that runs the app's desktop entry again (03 §6.4.4).
pub const TASK_NEW_WINDOW: &str = "New window";
/// The task menu's entry that kills the app's processes (`kill-window`).
pub const TASK_FORCE_KILL: &str = "Force kill";

/// The task menu's close entry for an app with `windows` windows: "Close window" for one,
/// "Close all windows" for more.
pub fn task_close(windows: usize) -> &'static str {
    if windows > 1 {
        "Close all windows"
    } else {
        "Close window"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pill_says_what_it_is_and_how_full() {
        assert_eq!(pill_tooltip(Some(3), None, 2), "Workspace 3 · 2 windows");
        assert_eq!(pill_tooltip(Some(1), Some("web"), 1), "web · 1 window");
        assert_eq!(pill_tooltip(Some(4), None, 0), "Workspace 4 · no windows");
    }
}
