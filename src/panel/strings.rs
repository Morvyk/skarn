//! Every string the panel shows (03 C29, contract §1.5): British English, in one place, so the
//! wording is reviewed once and a later translation has one file to read.
//!
//! Each component appends its own section (A); the framework's and the bar's come first.

// ---- the framework ------------------------------------------------------------------------

/// The line a component shows where a service it relies on is held by another program (03 C26,
/// 04 PN-31): another notification daemon, another tray watcher, another polkit agent.
pub const HANDLED_ELSEWHERE: &str = "Handled by another program";

/// The control centre's polkit line: `line` (what [`HANDLED_ELSEWHERE`] says) after the service.
pub fn polkit_elsewhere(line: &str) -> String {
    format!("Polkit: {line}")
}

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

// ---- the tray (CMP.8) ---------------------------------------------------------------------

/// The one row of a tray menu whose program did not answer within the request's 2 s (03 §6.5).
pub const TRAY_NO_RESPONSE: &str = "No response";

/// The one row of a tray submenu that was read and holds nothing.
pub const TRAY_MENU_EMPTY: &str = "Empty";

/// A tray item's tooltip (03 §6.5): its tooltip's title over at most four lines of its body,
/// else its title.
pub fn tray_tooltip(title: &str, tooltip: Option<(&str, &str)>) -> String {
    let (head, body) = tooltip.unwrap_or_default();
    let body: Vec<&str> = body
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .take(4)
        .collect();
    let head = head.trim();
    match (head.is_empty(), body.is_empty()) {
        (true, true) => title.trim().to_owned(),
        (false, true) => head.to_owned(),
        (true, false) => body.join("\n"),
        (false, false) => format!("{head}\n{}", body.join("\n")),
    }
}

// ---- the clock and the calendar (CMP.3) ----------------------------------------------------

/// The months' names, January first.
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The weekdays' names, Monday first.
const WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// The name of `month` (1..=12; nothing out of range).
pub fn month_name(month: u32) -> &'static str {
    month
        .checked_sub(1)
        .and_then(|index| MONTHS.get(index as usize))
        .copied()
        .unwrap_or_default()
}

/// The calendar's header, the full date in British order (03 §6.9): "Sunday 27 September 2026".
pub fn full_date(date: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    let weekday = WEEKDAYS[date.weekday().num_days_from_monday() as usize];
    format!("{weekday} {} {} {}", date.day(), month_name(date.month()), date.year())
}

/// The calendar's title, the month shown: "September 2026".
pub fn month_title(year: i32, month: u32) -> String {
    format!("{} {year}", month_name(month))
}

/// How far through the year it is, the left of the progress row: "Day 270 of 365".
pub fn year_day(day: u32, days: u32) -> String {
    format!("Day {day} of {days}")
}

/// The right of the progress row: the fraction of the year gone, to one decimal ("73.9%").
pub fn year_percent(fraction: f64) -> String {
    format!("{:.1}%", fraction * 100.0)
}

// ---- the opened apps (CMP.5) ---------------------------------------------------------------

/// The task menu's entry that runs the app's desktop entry again (03 §6.4.4).
pub const TASK_NEW_WINDOW: &str = "New window";
/// The task menu's entry that kills the app's processes (`kill-window`).
pub const TASK_FORCE_KILL: &str = "Force kill";
pub const TASK_PIN: &str = "Pin to panel";
pub const TASK_UNPIN: &str = "Unpin from panel";

// The window menu (a right click on a titlebar).
pub const WINDOW_MINIMIZE: &str = "Minimize";
pub const WINDOW_MAXIMIZE: &str = "Maximize";
pub const WINDOW_RESTORE: &str = "Restore";
pub const WINDOW_FULLSCREEN: &str = "Fullscreen";
pub const WINDOW_LEAVE_FULLSCREEN: &str = "Leave fullscreen";
/// A tick: the window lies above the windows that are not ticked.
pub const WINDOW_ALWAYS_ON_TOP: &str = "Always on top";
/// A tick: the window is on every workspace of its monitor.
pub const WINDOW_PINNED: &str = "On all workspaces";
pub const WINDOW_MOVE_TO_WORKSPACE: &str = "Move to workspace";
pub const WINDOW_MOVE_TO_OUTPUT: &str = "Move to monitor";
pub const WINDOW_CLOSE: &str = "Close";
/// The tick of the window menu and of the task menu: screen captures show the window (the task
/// menu: every window of the app) black.
pub const WINDOW_NO_SCREENCAST: &str = "No screen cast";

/// A row of the window menu's workspace submenu.
pub fn window_workspace(n: u32) -> String {
    format!("Workspace {n}")
}

/// The task menu's close entry for an app with `windows` windows: "Close window" for one,
/// "Close all windows" for more.
pub fn task_close(windows: usize) -> &'static str {
    if windows > 1 {
        "Close all windows"
    } else {
        "Close window"
    }
}

// ---- the lock screen (CMP.14) --------------------------------------------------------------

/// The password field's placeholder until PAM asks something else.
pub const LOCK_PASSWORD: &str = "Password";
/// A wrong password (PAM's `Wrong`).
pub const LOCK_WRONG: &str = "Wrong password";
/// An attempt that got no answer within its 60 s.
pub const LOCK_TIMED_OUT: &str = "Authentication timed out";
/// skarn-auth starting or restarting: the field waits (03 §6.11.6).
pub const LOCK_RESTARTING: &str = "Authentication service restarting…";
/// The field's placeholder while skarn-auth cannot check passwords.
pub const LOCK_UNAVAILABLE_FIELD: &str = "Authentication unavailable";
/// The line under the field then: the way out (03 §6.11.6).
pub const LOCK_UNAVAILABLE: &str = "Authentication unavailable. Switch to a text console (Ctrl+Alt+F2) to recover.";
/// Under the field while Caps Lock is on.
pub const CAPS_LOCK_ON: &str = "Caps Lock is on";
/// The notification of a lock refused because nothing could unlock it (contract A11).
pub const LOCKING_UNAVAILABLE: &str = "Locking is unavailable";
pub const LOCKING_UNAVAILABLE_BODY: &str = "Skarn cannot check passwords, so the screen was not locked.";

/// The lock screen's date, without the year: "Sunday 27 September" (03 §6.11.2).
pub fn lock_date(date: chrono::NaiveDate) -> String {
    use chrono::Datelike;
    let weekday = WEEKDAYS[date.weekday().num_days_from_monday() as usize];
    format!("{weekday} {} {}", date.day(), month_name(date.month()))
}

// ---- the mixer (CMP.10) -------------------------------------------------------------------

/// The mixer's tabs (03 §6.7.3).
pub const MIXER_TAB: &str = "Mixer";
pub const DEVICES_TAB: &str = "Devices";
/// The master blocks' titles.
pub const OUTPUT: &str = "Output";
pub const INPUT: &str = "Input";
/// The master dropdowns with no device to choose.
pub const NO_OUTPUTS: &str = "No output devices";
pub const NO_INPUTS: &str = "No input devices";
/// The Mixer tab without streams, and the Devices tab without cards.
pub const NO_STREAMS: &str = "No apps playing audio";
pub const NO_DEVICES: &str = "No sound devices";
/// Both tabs and the button's tooltip when the helper's audio cannot work (no PipeWire).
pub const AUDIO_UNAVAILABLE: &str = "Audio unavailable";
/// The profile that switches a card off.
pub const PROFILE_OFF: &str = "Off";

/// A volume as the mixer shows it: "45%".
pub fn volume_percent(percent: u32) -> String {
    format!("{percent}%")
}

/// The volume button's tooltip (03 §6.7.2): "Volume 45% · Speakers", "Muted · Speakers".
pub fn mixer_tooltip(percent: u32, muted: bool, sink: &str) -> String {
    if muted {
        format!("Muted · {sink}")
    } else {
        format!("Volume {percent}% · {sink}")
    }
}

// ---- the launcher (CMP.7) ------------------------------------------------------------------

/// The search field's placeholder (the port's `modules/Launcher.qml:167`).
pub const LAUNCHER_PLACEHOLDER: &str = "Search apps, calculate, convert, or search the web…";
/// The left pane's first two rows.
pub const LAUNCHER_FAVOURITES: &str = "Favourites";
pub const LAUNCHER_ALL_APPS: &str = "All Apps";
/// The calculator row's hint.
pub const LAUNCHER_ENTER_COPIES: &str = "Enter copies";
/// The grid's empty states (03 §6.2).
pub const LAUNCHER_FAVOURITES_EMPTY: &str = "Right-click an app to add it here";
pub const LAUNCHER_NO_MATCH: &str = "No apps match";
pub const LAUNCHER_LOADING: &str = "Loading applications…";
pub const LAUNCHER_UNAVAILABLE: &str = "Applications unavailable";
/// The context menu's favourite toggle.
pub const LAUNCHER_ADD_FAVOURITE: &str = "Add to Favourites";
pub const LAUNCHER_REMOVE_FAVOURITE: &str = "Remove from Favourites";

/// The web row: `Search the web for “q”`.
pub fn launcher_web_search(query: &str) -> String {
    format!("Search the web for “{query}”")
}

/// A category's row in the left pane (the port's `services/Apps.qml:14-29`).
pub fn launcher_category(category: crate::panel::launcher::search::Category) -> &'static str {
    use crate::panel::launcher::search::Category;
    match category {
        Category::AudioVideo => "Audio & Video",
        Category::Development => "Development",
        Category::Education => "Education",
        Category::Games => "Games",
        Category::Graphics => "Graphics",
        Category::Internet => "Internet",
        Category::Office => "Office",
        Category::Science => "Science",
        Category::Settings => "Settings",
        Category::System => "System",
        Category::Utilities => "Utilities",
        Category::Other => "Other",
    }
}

// ---- the wallpaper picker (CMP.13) --------------------------------------------------------

/// The picker's search field while it is empty.
pub const WALLPAPER_SEARCH: &str = "Search wallpapers";
/// The picker while the helper's first scan of the folder runs.
pub const WALLPAPER_SCANNING: &str = "Scanning…";
/// The picker when the query matches no picture.
pub const WALLPAPER_NO_MATCH: &str = "No wallpaper matches";

/// The picker's count: "386 images", "1 image".
pub fn wallpaper_count(count: usize) -> String {
    match count {
        1 => "1 image".to_owned(),
        n => format!("{n} images"),
    }
}

/// The picker's count while a query filters: "12 of 386 images".
pub fn wallpaper_matches(shown: usize, all: usize) -> String {
    match all {
        1 => format!("{shown} of 1 image"),
        n => format!("{shown} of {n} images"),
    }
}

/// The picker when the folder holds no picture.
pub fn wallpaper_folder_empty(folder: &str) -> String {
    format!("No images in {folder}")
}

/// The picker when the folder is not there.
pub fn wallpaper_folder_missing(folder: &str) -> String {
    format!("{folder} does not exist")
}

// ---- the hover preview (CMP.6) -------------------------------------------------------------

/// A window's picture before its first thumbnail is drawn (03 §6.4.3).
pub const TASK_NO_PREVIEW: &str = "No preview";

/// A window's caption in the preview: its workspace, and whether it is minimised: "WS 3",
/// "WS 3 · minimised", "minimised" without a workspace (03 §6.4.3).
pub fn task_preview_caption(workspace: &str, minimised: bool) -> String {
    let workspace = workspace.trim();
    match (workspace.is_empty(), minimised) {
        (true, false) => String::new(),
        (true, true) => "minimised".to_owned(),
        (false, false) => format!("WS {workspace}"),
        (false, true) => format!("WS {workspace} · minimised"),
    }
}

/// A stream's level beside its slider: its volume (1 = 100 %) in whole percent, "45%".
pub fn task_preview_level(volume: f32) -> String {
    let percent = if volume.is_finite() {
        (volume * 100.0).round().max(0.0)
    } else {
        0.0
    };
    format!("{percent:.0}%")
}

// ---- the polkit dialog (CMP.15) -------------------------------------------------------------

/// The polkit dialog's heading (03 §6.12).
pub const POLKIT_TITLE: &str = "Authentication required";
/// What the dialog says when polkit gave no message of its own.
pub const POLKIT_NO_MESSAGE: &str = "An application needs your permission to continue.";
/// The line under the field after a wrong password (03 §6.12).
pub const POLKIT_FAILED: &str = "Authentication failed, try again";
/// The field's placeholder while the conversation starts and while a password is being checked.
pub const POLKIT_WAITING: &str = "Please wait\u{2026}";
/// The dialog's buttons.
pub const POLKIT_CANCEL: &str = "Cancel";
pub const POLKIT_AUTHENTICATE: &str = "Authenticate";
/// The expander that shows what polkit says of the action, and the same when it is open.
pub const POLKIT_DETAILS: &str = "Details";
pub const POLKIT_HIDE_DETAILS: &str = "Hide details";
/// The first row of the details: polkit's id of the action.
pub const POLKIT_ACTION: &str = "Action";

/// The line above the field: who the request authenticates as. A group is named as one (polkit
/// offers the members of an administrators' group as such).
pub fn polkit_as(name: &str, group: bool) -> String {
    if group {
        format!("Authenticating as {name} (group)")
    } else {
        format!("Authenticating as {name}")
    }
}

// ---- the control centre and the power grid (CMP.11) ----------------------------------------

/// The control centre button's tooltip.
pub const CONTROL_CENTRE: &str = "Control centre";

/// The weather card without anything to show (03 §6.8.3).
pub const WEATHER_LOADING: &str = "Loading the weather…";
pub const WEATHER_NO_PLACE: &str = "Set the weather place in the config";
pub const WEATHER_UNAVAILABLE: &str = "Weather unavailable";

/// The media card without a player.
pub const NOTHING_PLAYING: &str = "Nothing playing";

/// A dial with no reading (before the first sample, without a GPU) and what the GPU dial says
/// without one (UX D18).
pub const DIAL_NONE: &str = "–";
pub const NO_GPU: &str = "No GPU";
/// The GPU dial's detail for a GPU the helper cannot read and did not name.
pub const GPU_UNSUPPORTED: &str = "Unsupported";

/// The power grid's hint line, and the line of a tile that logind would ask authentication for.
pub const POWER_HINT: &str = "←→↑↓ to choose, Enter to press, Esc to close";
pub const NEEDS_AUTHENTICATION: &str = "Needs authentication";

/// The weekday of `date`, "Sunday" (the clock card's line over the date).
pub fn weekday_name(date: chrono::NaiveDate) -> &'static str {
    use chrono::Datelike;
    WEEKDAYS[date.weekday().num_days_from_monday() as usize]
}

/// The ISO 8601 week under the clock card's date: "Week 39".
pub fn iso_week_label(week: u32) -> String {
    format!("Week {week}")
}

/// The weather's condition in words (03 §6.8.3).
pub fn weather_condition(condition: crate::panel::control_centre::weather::Condition) -> &'static str {
    use crate::panel::control_centre::weather::Condition;
    match condition {
        Condition::Clear => "Clear",
        Condition::PartlyCloudy => "Partly cloudy",
        Condition::Cloudy => "Cloudy",
        Condition::Fog => "Fog",
        Condition::Drizzle => "Drizzle",
        Condition::Rain => "Rain",
        Condition::Snow => "Snow",
        Condition::Thunderstorm => "Thunderstorm",
    }
}

/// The weather's second line: "H 16°  L 9°  Humidity 72%", leaving out the extremes the helper did
/// not send.
pub fn weather_detail(high: Option<String>, low: Option<String>, humidity: u8) -> String {
    let mut parts = Vec::new();
    if let Some(high) = high {
        parts.push(format!("H {high}"));
    }
    if let Some(low) = low {
        parts.push(format!("L {low}"));
    }
    parts.push(format!("Humidity {humidity}%"));
    parts.join("  ")
}

/// The note on weather the helper could not refresh: "updated 14:05".
pub fn weather_updated(time: &str) -> String {
    if time.is_empty() {
        "not updated".to_owned()
    } else {
        format!("updated {time}")
    }
}

/// The loop button's state in words.
pub fn loop_name(status: Option<skarn_panel_proto::panel::LoopStatus>) -> &'static str {
    use skarn_panel_proto::panel::LoopStatus;
    match status {
        None | Some(LoopStatus::None) => "Loop off",
        Some(LoopStatus::Playlist) => "Loop playlist",
        Some(LoopStatus::Track) => "Loop track",
    }
}

/// What a device with a battery is, for one that gives no name of its own.
pub fn battery_kind(kind: skarn_panel_proto::panel::BatteryKind) -> &'static str {
    use skarn_panel_proto::panel::BatteryKind;
    match kind {
        BatteryKind::System => "Battery",
        BatteryKind::Ups => "UPS",
        BatteryKind::Mouse => "Mouse",
        BatteryKind::Keyboard => "Keyboard",
        BatteryKind::Touchpad => "Touchpad",
        BatteryKind::Pen => "Pen",
        BatteryKind::Controller => "Controller",
        BatteryKind::Headset => "Headset",
        BatteryKind::Speaker => "Speaker",
        BatteryKind::Phone => "Phone",
        BatteryKind::Tablet => "Tablet",
        BatteryKind::Computer => "Computer",
        BatteryKind::Other => "Device",
    }
}

/// One of several devices that give no name: "Battery 2".
pub fn battery_numbered(kind: &str, nth: usize) -> String {
    format!("{kind} {nth}")
}

/// A battery's charge: "25%".
pub fn battery_percent(percent: u8) -> String {
    format!("{percent}%")
}

/// What a row of the batteries says to an anchor: "Logitech G309 25%", "Battery 87% charging".
pub fn battery_line(name: &str, percent: u8, charging: bool) -> String {
    if charging {
        format!("{name} {percent}% charging")
    } else {
        format!("{name} {percent}%")
    }
}

/// A dial's percentage, whole: "45%".
pub fn dial_percent(percent: f32) -> String {
    format!("{}%", percent.round().max(0.0) as u32)
}

/// A memory dial's detail: "12.3 / 31.2 GiB".
pub fn memory_detail(used: &str, total: &str) -> String {
    format!("{used} / {total} GiB")
}

/// A tile of the power grid.
pub fn power_label(choice: crate::panel::power_grid::PowerChoice) -> &'static str {
    use crate::panel::power_grid::PowerChoice;
    match choice {
        PowerChoice::Lock => "Lock",
        PowerChoice::LogOut => "Log out",
        PowerChoice::Sleep => "Sleep",
        PowerChoice::Hibernate => "Hibernate",
        PowerChoice::Reboot => "Reboot",
        PowerChoice::PowerOff => "Shut down",
    }
}

/// The line under the grid while a tile is armed: "Press again to reboot".
pub fn power_armed(choice: crate::panel::power_grid::PowerChoice) -> String {
    use crate::panel::power_grid::PowerChoice;
    let what = match choice {
        PowerChoice::LogOut => "log out",
        PowerChoice::Reboot => "reboot",
        PowerChoice::PowerOff => "shut down",
        other => return format!("Press again to {}", power_label(other).to_lowercase()),
    };
    format!("Press again to {what}")
}

#[cfg(test)]
mod control_centre_tests {
    use super::*;
    use crate::panel::power_grid::PowerChoice;

    #[test]
    fn the_weather_and_the_dials_read_in_words() {
        assert_eq!(
            weather_detail(Some("16°".into()), Some("9°".into()), 72),
            "H 16°  L 9°  Humidity 72%"
        );
        assert_eq!(weather_detail(None, Some("9°".into()), 5), "L 9°  Humidity 5%");
        assert_eq!(weather_updated("14:05"), "updated 14:05");
        assert_eq!(dial_percent(45.4), "45%");
        assert_eq!(dial_percent(99.6), "100%");
        assert_eq!(memory_detail("12.3", "31.2"), "12.3 / 31.2 GiB");
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        assert_eq!(weekday_name(date), "Sunday");
        assert_eq!(iso_week_label(39), "Week 39");
    }

    #[test]
    fn an_armed_tile_says_what_the_next_press_does() {
        assert_eq!(power_armed(PowerChoice::LogOut), "Press again to log out");
        assert_eq!(power_armed(PowerChoice::Reboot), "Press again to reboot");
        assert_eq!(power_armed(PowerChoice::PowerOff), "Press again to shut down");
        assert_eq!(power_label(PowerChoice::PowerOff), "Shut down");
    }
}

// ---- the clipboard manager (CMP.12) -------------------------------------------------------

/// The manager's search field while it is empty (Q `modules/Clipboard.qml:88`).
pub const CLIPBOARD_SEARCH: &str = "Search clipboard…";
/// The list when the history holds nothing.
pub const CLIPBOARD_EMPTY: &str = "Clipboard is empty";
/// The list before the helper's first snapshot of the history.
pub const CLIPBOARD_LOADING: &str = "Loading…";
/// The list with `[panel.clipboard] enable = false`.
pub const CLIPBOARD_OFF: &str = "Clipboard history is off";
/// The list when the query matches nothing.
pub const CLIPBOARD_NO_MATCH: &str = "Nothing in the history matches";
/// The line over the list after the wipe button's first press.
pub const CLIPBOARD_WIPE_ARMED: &str = "Press again to clear the history";
/// The line over the list while the panel helper is down: the entries shown are the last it sent
/// and cannot be picked.
pub const CLIPBOARD_HELPER_DOWN: &str = "The panel helper is not running";

/// A size the way the history shows it: "512 B", "48 KiB", "2.1 MiB".
pub fn byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if value < KIB * KIB {
        format!("{:.0} KiB", value / KIB)
    } else if value < KIB * KIB * KIB {
        format!("{:.1} MiB", value / (KIB * KIB))
    } else {
        format!("{:.1} GiB", value / (KIB * KIB * KIB))
    }
}

/// The line under a picture of the history: "1920×1080 · PNG · 2.1 MiB" (Q `:173`).
pub fn clipboard_image_caption(width: u32, height: u32, mime: &str, bytes: u64) -> String {
    let format = mime.strip_prefix("image/").unwrap_or(mime);
    let format = format.split(['+', ';']).next().unwrap_or(format).to_uppercase();
    format!("{width}×{height} · {format} · {}", byte_size(bytes))
}

/// When an entry of the history was copied, as a person says it: "just now", "2 minutes ago",
/// "yesterday", then a date. `now` and `then` are Unix milliseconds, `offset_s` the local time's
/// distance from UTC.
pub fn clipboard_age(now_ms: i64, then_ms: i64, offset_s: i32) -> String {
    super::network::strings::last_used(now_ms.div_euclid(1000), then_ms.div_euclid(1000), offset_s)
}

/// The meta line of a row: "Firefox · 2 minutes ago".
pub fn clipboard_meta(app: &str, age: &str) -> String {
    format!("{app} · {age}")
}

/// What a file row of the history leaves out: "+3 more".
pub fn clipboard_more(count: u32) -> String {
    format!("+{count} more")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_says_where_a_window_is_and_how_loud_an_app_plays() {
        assert_eq!(task_preview_caption("3", false), "WS 3");
        assert_eq!(task_preview_caption("3", true), "WS 3 · minimised");
        assert_eq!(task_preview_caption("", true), "minimised");
        assert_eq!(task_preview_caption(" ", false), "");
        assert_eq!(task_preview_level(0.454), "45%");
        assert_eq!(task_preview_level(1.5), "150%");
        assert_eq!(task_preview_level(f32::NAN), "0%");
    }

    #[test]
    fn the_lock_screen_names_the_day_without_the_year() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        assert_eq!(lock_date(date), "Sunday 27 September");
    }

    #[test]
    fn the_wallpaper_picker_counts_in_words() {
        assert_eq!(wallpaper_count(386), "386 images");
        assert_eq!(wallpaper_count(1), "1 image");
        assert_eq!(wallpaper_count(0), "0 images");
        assert_eq!(wallpaper_matches(12, 386), "12 of 386 images");
        assert_eq!(wallpaper_matches(1, 1), "1 of 1 image");
    }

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

    #[test]
    fn a_tray_tooltip_is_its_title_and_four_lines_of_body_else_the_items_title() {
        assert_eq!(tray_tooltip("nm-applet", None), "nm-applet");
        assert_eq!(tray_tooltip("nm-applet", Some((" ", ""))), "nm-applet");
        assert_eq!(tray_tooltip("x", Some(("Wi-Fi", ""))), "Wi-Fi");
        assert_eq!(
            tray_tooltip("x", Some(("Updates", "1\n\n2\n3\n4\n5"))),
            "Updates\n1\n2\n3\n4"
        );
        assert_eq!(tray_tooltip("x", Some(("", "only body"))), "only body");
    }

    #[test]
    fn the_mixer_says_the_level_and_the_device() {
        assert_eq!(volume_percent(45), "45%");
        assert_eq!(mixer_tooltip(45, false, "Speakers"), "Volume 45% · Speakers");
        assert_eq!(mixer_tooltip(45, true, "Speakers"), "Muted · Speakers");
    }

    #[test]
    fn the_calendar_names_dates_in_british_order() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        assert_eq!(full_date(date), "Sunday 27 September 2026");
        assert_eq!(month_title(2027, 1), "January 2027");
        assert_eq!(year_day(270, 365), "Day 270 of 365");
        assert_eq!(year_percent(0.7391), "73.9%");
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }
}
