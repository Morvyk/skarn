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

// ---- notifications (CMP.9) ----------------------------------------------------------------

/// The history popup's title.
pub const NOTIFICATIONS: &str = "Notifications";
/// The history with nothing in it, and the bell's tooltip then.
pub const NO_NOTIFICATIONS: &str = "No notifications";
/// The toggle in the history's header, and the bell's tooltip while it is on.
pub const DO_NOT_DISTURB: &str = "Do not disturb";
/// The history's button that dismisses every notification.
pub const CLEAR: &str = "Clear";
/// The app name of a notification whose sender gave none.
pub const NOTIFICATION: &str = "Notification";

/// The bell's tooltip: "1 notification", "3 notifications", "No notifications" (03 §6.6.2).
pub fn notifications_tooltip(count: usize) -> String {
    match count {
        0 => NO_NOTIFICATIONS.to_owned(),
        1 => "1 notification".to_owned(),
        n => format!("{n} notifications"),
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

    #[test]
    fn the_bell_counts_in_words() {
        assert_eq!(notifications_tooltip(0), "No notifications");
        assert_eq!(notifications_tooltip(1), "1 notification");
        assert_eq!(notifications_tooltip(3), "3 notifications");
    }
}
