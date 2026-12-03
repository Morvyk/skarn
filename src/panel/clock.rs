//! The clock (03 §6.9, UX §4, U1: the bar's far right): `clock_format` in bold body text, its
//! tooltip `clock_tooltip_format` after 500 ms of rest, and a click that toggles the calendar
//! ([`super::calendar`]) above it.
//!
//! What it shows of the wall clock decides how often the wall clock ticks (A15): its text changes
//! on the minute with the default `%H:%M`, so the bar asks for seconds only when the format shows
//! them, and the tooltip (`%H:%M:%S`) asks for them only while it is open. An idle desktop
//! therefore wakes once a minute for the clock and damages only its rectangle then. Its width is
//! that of the format's widest output, so the bar never moves as it ticks. In a bar that is a
//! column (along the left or the right edge) the text is stacked: its words one under the other,
//! and a time too wide for the bar hours over minutes ([`bar::stacked`]).
//!
//! The date helpers the calendar and the control centre's clock card use (CMP.11) are here too.

use chrono::{NaiveDate, NaiveDateTime};

use super::{
    bar::{self, BarItem, Slot, SlotPlace},
    calendar::CalendarPopup,
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    config::ClockFormat,
    host::{AnchorSpec, AnchorState, MouseButton, WallWants},
    theme::PanelText,
};
use crate::ui::kit::{
    measure::TextMeasure,
    time::{Resolution, WallTime},
    widget_id,
    widgets::row::{ButtonContent, Label},
    WidgetId,
};

/// The clock's widget.
pub const CLOCK: WidgetId = widget_id("bar/clock");

/// An instant whose formatted digits are as wide as any (the template is its digits as `0`):
/// two-digit day, month, hours, minutes and seconds.
fn reference_time() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2000, 12, 28)
        .and_then(|day| day.and_hms_opt(23, 59, 59))
        .unwrap_or_default()
}

/// `time` in `format` (checked when the config was read); nothing while the local offset is not
/// known yet (02 §10.4: nothing rather than a wrong time).
pub fn format_time(time: &WallTime, format: &ClockFormat) -> String {
    if time.provisional {
        return String::new();
    }
    time.local().format_with_items(format.items()).to_string()
}

/// The local date of `time` (UTC's while the offset is not known yet).
pub fn local_date(time: &WallTime) -> NaiveDate {
    time.local().date()
}

/// The ISO 8601 week number of `date` (Monday first; week 1 holds the year's first Thursday), as
/// the calendar's week column shows it.
pub fn iso_week(date: NaiveDate) -> u32 {
    use chrono::Datelike;
    date.iso_week().week()
}

/// How far through its year `local` is: the day of the year (1-based), the year's length in days
/// (365 or 366) and the fraction of the year elapsed since 1 January 00:00 (local, as the date).
pub fn year_progress(local: NaiveDateTime) -> (u32, u32, f64) {
    use chrono::Datelike;
    let year = local.year();
    let start = NaiveDate::from_ymd_opt(year, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0));
    let next = NaiveDate::from_ymd_opt(year + 1, 1, 1).and_then(|d| d.and_hms_opt(0, 0, 0));
    let (Some(start), Some(next)) = (start, next) else {
        return (local.ordinal(), 365, 0.0);
    };
    let span = (next - start).num_milliseconds() as f64;
    let fraction = ((local - start).num_milliseconds() as f64 / span).clamp(0.0, 1.0);
    (local.ordinal(), (next - start).num_days() as u32, fraction)
}

/// The clock (see the module documentation).
#[derive(Debug, Default)]
pub struct Clock {
    /// The text it showed at the last tick.
    shown: String,
}

impl Component for Clock {
    fn slot(&self) -> Slot {
        Slot::Clock
    }

    fn bar_item(&self, cx: &Cx<'_>, measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        let sample = reference_time()
            .format_with_items(cx.config.clock_format.items())
            .to_string();
        let font = cx.theme.font(PanelText::Strong);
        let template = bar::digits_template(&sample);
        if cx.theme.bar_vertical() {
            // As long as its lines are tall; the widest output has the most lines.
            let lines = bar::stacked(&template, font, bar::column_room(cx.theme.bar_height));
            return Some(BarItem::Fixed(bar::stacked_length(lines.iter().map(|_| font))));
        }
        Some(BarItem::Fixed(bar::text_button_width(measure, &template, font)))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let text = format_time(&cx.now, &cx.config.clock_format);
        let font = cx.theme.font(PanelText::Strong);
        let open = cx.open == Some(CLOCK);
        if paint.vertical {
            let lines = bar::stacked(&text, font, bar::column_room(cx.theme.bar_height));
            let labels: Vec<Label<'_>> = lines.iter().map(|line| Label::new(line, font)).collect();
            bar::button(paint, CLOCK, place.rect, &ButtonContent::Stack(&labels), open, true);
            return;
        }
        let label = Label::new(&text, font);
        bar::button(paint, CLOCK, place.rect, &ButtonContent::Text(label), open, true);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let text = format_time(&cx.now, &cx.config.clock_format);
        let anchor = AnchorSpec::widget("clock", CLOCK).state(AnchorState {
            open: cx.open == Some(CLOCK),
            ..AnchorState::default()
        });
        // Nothing is drawn before the local offset is known: no label either.
        vec![if text.is_empty() { anchor } else { anchor.label(text) }]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == CLOCK
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Calendar,
                output: cx.output.to_owned(),
            }],
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        Some(format_time(&cx.now, &cx.config.clock_tooltip_format)).filter(|text| !text.is_empty())
    }

    fn tooltip_wants(&self, cx: &Cx<'_>, _widget: WidgetId) -> WallWants {
        WallWants {
            seconds: cx.config.clock_tooltip_format.resolution() == Resolution::Second,
            at_unix_ms: None,
        }
    }

    fn wall_wants(&self, cx: &Cx<'_>) -> WallWants {
        WallWants {
            seconds: cx.config.clock_format.resolution() == Resolution::Second,
            at_unix_ms: None,
        }
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        let now = format_time(&world.wall, &world.config.clock_format);
        let changed = now != self.shown;
        self.shown = now;
        changed
    }

    fn config_changed(&mut self, world: &World) {
        self.shown = format_time(&world.wall, &world.config.clock_format);
    }

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        (*id == PopupId::Calendar).then(|| {
            let mut popup = CalendarPopup::new(local_date(&cx.now));
            popup.see(&cx.now);
            Box::new(popup) as Box<dyn PanelPopup>
        })
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Calendar).then_some(CLOCK)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{fixtures, testkit::PanelHarness, theme::PanelTheme},
        ui::kit::TOOLTIP_DELAY,
    };

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn iso_weeks_edge_years() {
        assert_eq!(iso_week(date(2020, 12, 31)), 53);
        assert_eq!(iso_week(date(2021, 1, 3)), 53);
        assert_eq!(iso_week(date(2021, 1, 4)), 1);
        assert_eq!(iso_week(date(2026, 12, 28)), 53);
        // The fixture's Sunday.
        assert_eq!(iso_week(date(2026, 9, 27)), 39);
    }

    #[test]
    fn year_progress_counts_days_and_leap_years() {
        let at = |y, m, d, h| date(y, m, d).and_hms_opt(h, 0, 0).unwrap();
        assert_eq!(year_progress(at(2026, 1, 1, 0)), (1, 365, 0.0));
        let (day, days, fraction) = year_progress(at(2026, 9, 27, 14));
        assert_eq!((day, days), (270, 365));
        assert!((fraction - (269.0 + 14.0 / 24.0) / 365.0).abs() < 1e-9);
        // 2024 is a leap year: 29 February is day 60 of 366.
        assert_eq!(year_progress(at(2024, 2, 29, 0)).0, 60);
        assert_eq!(year_progress(at(2024, 12, 31, 23)).1, 366);
        assert!(year_progress(at(2100, 12, 31, 23)).2 < 1.0);
        assert_eq!(year_progress(at(2100, 3, 1, 0)).1, 365, "2100 is not a leap year");
    }

    #[test]
    fn the_clock_shows_nothing_before_the_offset_is_known() {
        let world = World::new(PanelTheme::default(), Default::default());
        assert!(world.wall.provisional);
        assert_eq!(format_time(&world.wall, &world.config.clock_format), "");
        let wall = fixtures::wall(Duration::ZERO);
        assert_eq!(format_time(&wall, &world.config.clock_format), "14:05");
        assert_eq!(format_time(&wall, &world.config.clock_tooltip_format), "14:05:10");
        assert_eq!(local_date(&wall), date(2026, 9, 27));
        // Two hours east, it is later.
        let east = WallTime {
            utc_offset_s: 7200,
            ..wall
        };
        assert_eq!(format_time(&east, &world.config.clock_format), "16:05");
    }

    #[test]
    fn minute_change_is_the_only_bar_damage() {
        // The bar is laid out again only when the clock's text changes: the seconds within a
        // minute change nothing, the minute does (the preview checks the damage it makes).
        let mut world = World::new(PanelTheme::default(), Default::default());
        world.wall = fixtures::wall(Duration::ZERO);
        let mut clock = Clock::default();
        clock.config_changed(&world);
        for second in 1..50 {
            world.wall.unix_ms = fixtures::UNIX_MS + second * 1000;
            assert!(!clock.wall_changed(&world), "{second} s later");
        }
        world.wall.unix_ms = fixtures::UNIX_MS + 50_000;
        assert!(clock.wall_changed(&world), "14:06");
        assert!(!clock.wall_changed(&world));
        // It asks for no seconds with the default format, for them with one that shows them.
        let cx = world.cx(fixtures::OUTPUT, None);
        assert_eq!(clock.wall_wants(&cx), WallWants::default());
        assert!(clock.tooltip_wants(&cx, CLOCK).seconds);
        world.config.clock_format = world.config.clock_tooltip_format.clone();
        let cx = world.cx(fixtures::OUTPUT, None);
        assert!(clock.wall_wants(&cx).seconds);
    }

    #[test]
    fn tooltip_ticks_only_while_visible() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clock's tooltip");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);
        // Resting on the clock but not yet 500 ms: no tooltip, no seconds.
        h.hover("clock", TOOLTIP_DELAY / 2);
        assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "tooltip"));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);
        h.advance(TOOLTIP_DELAY);
        assert_eq!(h.anchor("tooltip").1.label.as_deref(), Some("14:05:10"));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Second);
        for second in 11..14 {
            h.advance(Duration::from_secs(1));
            let label = format!("14:05:{second}");
            assert_eq!(h.anchor("tooltip").1.label.as_deref(), Some(label.as_str()));
        }
        // The pointer leaves: the tooltip closes and the clock is back to minutes.
        let launcher = h.anchor_point("launcher");
        h.move_to(launcher);
        assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "tooltip"));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);
    }

    #[test]
    fn the_clock_shows_the_injected_time() {
        // 03 §6.9's `panel_clock_shows_injected_time`, in process: 2026-01-01T09:05 UTC.
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the injected time");
        h.set_wall_clock(1_767_258_300_000, 0);
        assert_eq!(h.anchor("clock").1.label.as_deref(), Some("09:05"));
        h.hover("clock", TOOLTIP_DELAY);
        assert_eq!(h.anchor("tooltip").1.label.as_deref(), Some("09:05:00"));
        // The clock is the bar's last item, at its far right: the floating card's edge (8 px in)
        // less the bar's own.
        let (_, clock) = h.anchor("clock");
        assert_eq!(clock.rect.loc.x + clock.rect.size.w, 1280 - 8 - bar::EDGE);
    }
}
