//! The list's sizes and dates, as text (04 §11.4). English only, as every label of the dialog.

use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, FixedOffset, TimeZone, Utc};

/// A size as GLib's `g_format_size` writes it, in SI units: "1 byte", "999 bytes", "1.0 kB",
/// "12.1 kB", "4.7 MB". The value is rounded half up to one decimal before the unit is chosen,
/// so 999 950 bytes are "1.0 MB" (GLib writes "1000.0 kB"). The space is a plain one where
/// GLib has a no-break space; the list never wraps.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["kB", "MB", "GB", "TB", "PB", "EB"];
    match bytes {
        1 => return "1 byte".into(),
        0..1000 => return format!("{bytes} bytes"),
        _ => {}
    }
    // In whole tenths of the unit, in integers so the rounding is exact.
    let bytes = u128::from(bytes);
    let mut divisor = 1000u128;
    for unit in UNITS {
        let tenths = (bytes * 10 + divisor / 2) / divisor;
        if tenths < 10_000 || unit == UNITS[UNITS.len() - 1] {
            return format!("{}.{} {unit}", tenths / 10, tenths % 10);
        }
        divisor *= 1000;
    }
    unreachable!("the last unit always fits")
}

/// When a file was modified, in `zone` (`chrono::Local` in the dialog), as seen at `now`
/// (04 §11.4):
///
/// | when | shown as |
/// |------|----------|
/// | today | "14:02" |
/// | yesterday | "Yesterday 14:02" |
/// | 2 to 6 days ago | "Wed 18:20" |
/// | earlier this year | "3 Sep" |
/// | before this year | "3 Sep 2024" |
/// | a later day than today | "22 Sep 2026 09:30" |
///
/// Days are calendar days in `zone`, each time at its own offset there, so a time is shown on
/// the day and at the hour its clock showed, also across a daylight saving change. A time later
/// today counts as today: a clock a little ahead on another machine is no reason for a full
/// date. A time chrono cannot represent (a forged mtime of the year 30 000) shows as nothing.
pub fn date<Tz: TimeZone>(time: SystemTime, now: SystemTime, zone: &Tz) -> String {
    let (Some(time), Some(now)) = (in_zone(time, zone), in_zone(now, zone)) else {
        return String::new();
    };
    let days = (now.date_naive() - time.date_naive()).num_days();
    let format = match days {
        ..0 => "%-d %b %Y %H:%M",
        0 => "%H:%M",
        1 => "Yesterday %H:%M",
        2..=6 => "%a %H:%M",
        _ if time.year() == now.year() => "%-d %b",
        _ => "%-d %b %Y",
    };
    time.format(format).to_string()
}

/// `time` at its offset in `zone`; `None` outside the years 1 to 9999.
///
/// chrono's own conversion from `SystemTime` panics outside the (much larger) range it can
/// represent, and a file's time is whatever someone set it to.
fn in_zone<Tz: TimeZone>(time: SystemTime, zone: &Tz) -> Option<DateTime<FixedOffset>> {
    let (seconds, nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (i64::try_from(after.as_secs()).ok()?, after.subsec_nanos()),
        // Before 1970: whole seconds rounded down, so the time keeps its minute.
        Err(before) => {
            let before = before.duration();
            let seconds = i64::try_from(before.as_secs()).ok()?;
            match before.subsec_nanos() {
                0 => (-seconds, 0),
                nanos => (-seconds - 1, 1_000_000_000 - nanos),
            }
        }
    };
    let utc = DateTime::<Utc>::from_timestamp(seconds, nanos)?;
    (1..=9999)
        .contains(&utc.year())
        .then(|| utc.with_timezone(zone).fixed_offset())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    #[test]
    fn sizes() {
        let cases = [
            (0, "0 bytes"),
            (1, "1 byte"),
            (2, "2 bytes"),
            (999, "999 bytes"),
            (1000, "1.0 kB"),
            (1049, "1.0 kB"),
            (1050, "1.1 kB"),
            (12_100, "12.1 kB"),
            (999_949, "999.9 kB"),
            (999_950, "1.0 MB"),
            (1_000_000, "1.0 MB"),
            (4_700_000, "4.7 MB"),
            (1_234_567_890, "1.2 GB"),
            (999_999_999_999, "1.0 TB"),
            (2_500_000_000_000_000, "2.5 PB"),
            (u64::MAX, "18.4 EB"),
        ];
        for (bytes, text) in cases {
            assert_eq!(size(bytes), text, "{bytes}");
        }
    }

    /// Central European Summer Time.
    fn cest() -> FixedOffset {
        FixedOffset::east_opt(2 * 3600).unwrap()
    }

    /// The instant a clock in `zone` shows `text` (`YYYY-MM-DD HH:MM:SS`).
    fn at(text: &str, zone: &FixedOffset) -> SystemTime {
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
        let local = zone.from_local_datetime(&naive).unwrap();
        SystemTime::from(local.with_timezone(&Utc))
    }

    #[test]
    fn dates() {
        let zone = cest();
        // A Monday.
        let now = at("2026-09-21 14:30:00", &zone);
        let shown = |text: &str| date(at(text, &zone), now, &zone);
        assert_eq!(shown("2026-09-21 14:02:59"), "14:02");
        assert_eq!(shown("2026-09-21 00:00:00"), "00:00");
        assert_eq!(shown("2026-09-21 23:59:00"), "23:59");
        assert_eq!(shown("2026-09-20 23:59:59"), "Yesterday 23:59");
        assert_eq!(shown("2026-09-20 00:00:00"), "Yesterday 00:00");
        assert_eq!(shown("2026-09-19 18:20:00"), "Sat 18:20");
        assert_eq!(shown("2026-09-16 18:20:00"), "Wed 18:20");
        assert_eq!(shown("2026-09-15 09:05:00"), "Tue 09:05");
        assert_eq!(shown("2026-09-14 23:59:00"), "14 Sep");
        assert_eq!(shown("2026-09-03 12:00:00"), "3 Sep");
        assert_eq!(shown("2026-01-01 00:00:00"), "1 Jan");
        assert_eq!(shown("2025-12-31 23:59:00"), "31 Dec 2025");
        assert_eq!(shown("2024-09-03 12:00:00"), "3 Sep 2024");
        assert_eq!(shown("2026-09-22 09:30:00"), "22 Sep 2026 09:30");
        assert_eq!(shown("2031-01-05 00:00:00"), "5 Jan 2031 00:00");
    }

    #[test]
    fn days_are_those_of_the_zone() {
        // 22:30 UTC on the 20th is already the 21st in CEST, and still the 20th in UTC.
        let utc = FixedOffset::east_opt(0).unwrap();
        let now = at("2026-09-21 12:00:00", &cest());
        let time = at("2026-09-20 22:30:00", &utc);
        assert_eq!(date(time, now, &cest()), "00:30");
        assert_eq!(date(time, now, &utc), "Yesterday 22:30");
        let new_york = FixedOffset::west_opt(4 * 3600).unwrap();
        assert_eq!(date(time, now, &new_york), "Yesterday 18:30");
    }

    #[test]
    fn yesterday_and_weekdays_cross_the_new_year() {
        let zone = cest();
        let now = at("2027-01-01 00:10:00", &zone);
        assert_eq!(
            date(at("2026-12-31 23:00:00", &zone), now, &zone),
            "Yesterday 23:00"
        );
        assert_eq!(
            date(at("2026-12-27 08:00:00", &zone), now, &zone),
            "Sun 08:00"
        );
        assert_eq!(
            date(at("2026-12-25 08:00:00", &zone), now, &zone),
            "25 Dec 2026"
        );
    }

    #[test]
    fn times_out_of_range_show_nothing() {
        let zone = cest();
        let now = at("2026-09-21 14:30:00", &zone);
        let far = UNIX_EPOCH + Duration::from_secs(1 << 50);
        assert_eq!(date(far, now, &zone), "");
        assert_eq!(date(now, far, &zone), "");
        let long_ago = UNIX_EPOCH - Duration::from_secs(1 << 50);
        assert_eq!(date(long_ago, now, &zone), "");
        // Before 1970, sub-second times keep their minute.
        let utc = FixedOffset::east_opt(0).unwrap();
        let just_before = UNIX_EPOCH - Duration::from_millis(500);
        assert_eq!(date(just_before, now, &utc), "31 Dec 1969");
        let late = at("1969-12-31 23:59:00", &utc);
        let now = at("1970-01-01 10:00:00", &utc);
        assert_eq!(date(just_before, now, &utc), "Yesterday 23:59");
        assert_eq!(date(late, now, &utc), "Yesterday 23:59");
    }
}
