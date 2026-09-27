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

/// The calendar's button back to the current month.
pub const CALENDAR_TODAY: &str = "Today";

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
    fn the_calendar_names_dates_in_british_order() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 9, 27).unwrap();
        assert_eq!(full_date(date), "Sunday 27 September 2026");
        assert_eq!(month_title(2027, 1), "January 2027");
        assert_eq!(month_name(0), "");
        assert_eq!(month_name(13), "");
    }
}
