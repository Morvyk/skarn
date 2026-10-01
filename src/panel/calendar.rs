//! The calendar popup (03 §6.9, UX §4, C22), which the clock opens above itself. It follows the
//! user's Hyprland widget: a big ticking time, the full date, how far through the year it is, and
//! the kit's month grid ([`calendar`]) with ISO week numbers, Monday first.
//!
//! ```text
//! ┌ 344 (320 of content) ──────────────┐
//! │              14:05:10              │  28 px, bold; ticks each second while open
//! │      Sunday 27 September 2026      │  subtext
//! │ Day 270 of 365              73.9%  │  small; the percentage bold
//! │ ▰▰▰▰▰▰▰▰▰▰▰▰▰▰▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱▱ │  6 px track, accent fill
//! │ ────────────────────────────────── │
//! │ [‹]     September 2026        [›]  │  the title returns to today's month
//! │  W  Mo Tu We Th Fr Sa Su           │
//! │ 36  31  1  2  3  4  5  6           │  six weeks, always, 30 px tall
//! │ …                                  │
//! └────────────────────────────────────┘
//! ```
//!
//! One day is highlighted (`card_active`): today when it opens, then the one clicked or walked to
//! with the arrows, which cross into the next or previous month and show it. Page Up and Down and
//! the wheel over the grid turn the month (the highlight keeps its day of the month, cut to the
//! month's length), Home and a click on the title go back to today, Escape closes. The grid is one
//! focus stop (KIT.12): the kit walks its cells by index, and the arrows, Page Up and Down and
//! Home reach [`CalendarPopup`] as keys that moved no focus, so the popup keeps the highlighted
//! date and gives it to the grid as its focus (after a click, the first arrow only brings the focus
//! back to the grid). Clicking a day highlights it; there are no events.
//!
//! While it is open it asks the wall clock for seconds (A15) and shows the same elements in every
//! state, so a tick damages only the time's text (and the year block when its text or fill moves,
//! which is once a day for the text and about every 8.6 minutes for the tenths of a percent).
//!
//! The popup lists the anchors 04 §2.2 names: `calendar` (the surface, labelled with the header),
//! `calendar:day:<date>` (labelled with the day's number, `selected` when highlighted) and
//! `calendar:week:<n>`, with `calendar:{header, time, year, month, previous, next}`.

use chrono::{Datelike, Duration, NaiveDate};
use smithay::{
    input::keyboard::Keysym,
    utils::{Logical, Size},
};

use super::{
    clock::{local_date, year_progress},
    component::{Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    host::{AnchorSpec, AnchorState, MouseButton, WallWants},
    strings,
    theme::PanelText,
};
use crate::ui::{
    kit::{
        layout::LayoutCx,
        rect, widget_id,
        widgets::{
            calendar::{calendar, cell_date, cell_id, month_grid, Month, MonthGrid, CALENDAR_SIZE, WEEK_COLUMN},
            row::{panel_button, ButtonContent, Label, PanelButton},
            Ctx,
        },
        Align, Font, Frame, Rect, WidgetId, LINE_HEIGHT_SCALE,
    },
    UiKey,
};

/// The content's width (03 §6.9); the card adds [`PADDING`] either side.
const CONTENT: i32 = 320;
/// The card's width.
pub const WIDTH: i32 = CONTENT + 2 * PADDING;
/// The room around the content.
const PADDING: i32 = 12;
/// Between the rows.
const ROW_GAP: i32 = 8;
/// The year block's extra room above, and between its text row and its track.
const YEAR_TOP: i32 = 4;
const YEAR_GAP: i32 = 4;
/// The year track's height (its radius is half).
const TRACK: i32 = 6;
/// The navigation row's height, and the square arrows' side.
const NAV: i32 = 28;
/// The time's size, at a 13 px font (the port's 28).
const TIME_SIZE: u16 = 28;

const CARD: WidgetId = widget_id("calendar/card");
const HEADER: WidgetId = widget_id("calendar/header");
const TIME: WidgetId = widget_id("calendar/time");
const YEAR: WidgetId = widget_id("calendar/year");
const YEAR_PERCENT: WidgetId = widget_id("calendar/year-percent");
const TRACK_BG: WidgetId = widget_id("calendar/track");
const TRACK_FILL: WidgetId = widget_id("calendar/track-fill");
const RULE: WidgetId = widget_id("calendar/rule");
const TITLE: WidgetId = widget_id("calendar/title");
const PREVIOUS: WidgetId = widget_id("calendar/previous");
const NEXT: WidgetId = widget_id("calendar/next");
/// The grid; its cells are [`cell_id`]s of it.
const DAYS: WidgetId = widget_id("calendar/days");
/// The week numbers' anchors, one per row.
const WEEKS: WidgetId = widget_id("calendar/weeks");

/// The chevrons of the month row (Nerd Font: chevron-left, chevron-right).
const CHEVRON_LEFT: &str = "\u{f053}";
const CHEVRON_RIGHT: &str = "\u{f054}";

/// A transparent fill: a week number's anchor, which the kit's grid draws in its own widget.
const NONE: crate::decor::Rgba = crate::decor::Rgba::rgba(0, 0, 0, 0);

/// The anchor widget of the week number in row `row`.
fn week_id(row: usize) -> WidgetId {
    WEEKS.wrapping_add(row as u64)
}

/// The height of a line of `font`.
fn line(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// The day of `month` numbered as `day`, cut to the month's length.
fn same_day_in(month: Month, day: u32) -> Option<NaiveDate> {
    let first = month.first()?;
    let last = month.next().first().map_or(31, |next| (next - Duration::days(1)).day());
    first.with_day(day.min(last))
}

/// The time as the popup shows it, `14:05:10` (nothing before the local offset is known).
fn time_text(now: &crate::ui::kit::time::WallTime) -> String {
    if now.provisional {
        String::new()
    } else {
        now.local().format("%H:%M:%S").to_string()
    }
}

/// The year block's two texts and the fraction: "Day 270 of 365", "73.9%".
fn year_texts(now: &crate::ui::kit::time::WallTime) -> (String, String, f64) {
    if now.provisional {
        return (String::new(), String::new(), 0.0);
    }
    let (day, days, fraction) = year_progress(now.local());
    (strings::year_day(day, days), strings::year_percent(fraction), fraction)
}

/// The calendar popup (see the module documentation).
#[derive(Debug)]
pub struct CalendarPopup {
    /// The local date, as of the last tick.
    today: NaiveDate,
    /// The time text shown, as of the last tick.
    time: String,
    /// The year block's texts as of the last tick (the day count, the percentage).
    year: (String, String),
    /// The month shown.
    shown: Month,
    /// The highlighted day (it may lie in the grid outside the month shown).
    highlight: NaiveDate,
}

impl CalendarPopup {
    /// The calendar as it opens: today's month, today highlighted.
    pub fn new(today: NaiveDate) -> CalendarPopup {
        CalendarPopup {
            today,
            time: String::new(),
            year: Default::default(),
            shown: Month::of(today),
            highlight: today,
        }
    }

    /// Notes what `now` shows of the time and the year block; whether either differs from the
    /// last time (the popup is drawn again only then).
    pub fn see(&mut self, now: &crate::ui::kit::time::WallTime) -> bool {
        let time = time_text(now);
        let (day, percent, _) = year_texts(now);
        let changed = time != self.time || day != self.year.0 || percent != self.year.1;
        self.time = time;
        self.year = (day, percent);
        changed
    }

    /// The grid shown, the highlighted day selected.
    pub fn grid(&self) -> MonthGrid {
        let mut grid = month_grid(self.shown, self.today);
        for cell in grid.0.iter_mut().flatten() {
            cell.selected = cell.date == self.highlight;
        }
        grid
    }

    /// Shows `month`; the highlight keeps its day of the month.
    fn turn_to(&mut self, month: Month) {
        if let Some(day) = same_day_in(month, self.highlight.day()) {
            self.shown = month;
            self.highlight = day;
        }
    }

    /// Highlights `date` and shows its month.
    fn go_to(&mut self, date: NaiveDate) {
        self.highlight = date;
        self.shown = Month::of(date);
    }

    /// Moves the highlight `days` on (back when negative), across months.
    fn step(&mut self, days: i64) {
        if let Some(date) = self.highlight.checked_add_signed(Duration::days(days)) {
            self.go_to(date);
        }
    }

    /// Where its parts go in a card `width` wide.
    fn parts(&self, cx: &Cx<'_>, width: i32) -> Parts {
        let theme = cx.theme;
        let big = Font {
            bold: true,
            ..theme.font(PanelText::Display(TIME_SIZE))
        };
        let inner = width - 2 * PADDING;
        let mut y = PADDING;
        let mut take = |h: i32, gap: i32| {
            let at = rect(PADDING, y, inner, h);
            y += h + gap;
            at
        };
        let time = take(line(big), ROW_GAP);
        let header = take(theme.line(PanelText::Body), ROW_GAP + YEAR_TOP);
        let year = take(theme.line(PanelText::Caption), YEAR_GAP);
        let track = take(TRACK, ROW_GAP);
        let rule = take(1, ROW_GAP);
        let nav = take(NAV, ROW_GAP);
        // The day columns share what the week column and its gap leave, as the port's do.
        let grid = rect(PADDING, y, inner, CALENDAR_SIZE.1);
        Parts {
            big,
            time,
            header,
            year,
            track,
            rule,
            previous: rect(nav.loc.x, nav.loc.y, NAV, NAV),
            title: rect(nav.loc.x + NAV, nav.loc.y, nav.size.w - 2 * NAV, NAV),
            next: rect(nav.loc.x + nav.size.w - NAV, nav.loc.y, NAV, NAV),
            grid,
            height: grid.loc.y + grid.size.h + PADDING,
        }
    }
}

/// Where the popup's parts are (card-local).
struct Parts {
    big: Font,
    time: Rect,
    header: Rect,
    year: Rect,
    track: Rect,
    rule: Rect,
    previous: Rect,
    title: Rect,
    next: Rect,
    grid: Rect,
    height: i32,
}

impl PanelPopup for CalendarPopup {
    fn id(&self) -> PopupId {
        PopupId::Calendar
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        (WIDTH, self.parts(cx, WIDTH).height).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let parts = self.parts(cx, size.w);
        let theme = lcx.theme;
        let panel = cx.theme;
        let ctx = Ctx {
            theme,
            state: lcx.state,
        };
        // No border: the popup's shadow draws its edge, as the menus'.
        frame.fill((CARD, 0), frame.bounds(), theme.card, [theme.radius as f32; 4]);
        frame.text(
            (TIME, 0),
            parts.time,
            &time_text(&cx.now),
            parts.big,
            panel.text,
            Align::Centre,
        );
        frame.text(
            (HEADER, 0),
            parts.header,
            &strings::full_date(self.today),
            panel.font(PanelText::Body),
            panel.subtext,
            Align::Centre,
        );

        // How far through the year: the day count and the percentage over a track.
        let (day, percent, fraction) = year_texts(&cx.now);
        let small = panel.font(PanelText::Caption);
        frame.text((YEAR, 0), parts.year, &day, small, panel.subtext, Align::Start);
        frame.text(
            (YEAR_PERCENT, 0),
            parts.year,
            &percent,
            Font { bold: true, ..small },
            panel.text,
            Align::End,
        );
        let radius = [TRACK as f32 / 2.0; 4];
        frame.fill((TRACK_BG, 0), parts.track, panel.divider, radius);
        let filled = (f64::from(parts.track.size.w) * fraction).round() as i32;
        let fill = rect(parts.track.loc.x, parts.track.loc.y, filled, TRACK);
        // Always emitted (L45): an empty fill is transparent, not missing.
        frame.fill(
            (TRACK_FILL, 0),
            fill,
            if filled > 0 { panel.accent } else { NONE },
            radius,
        );
        frame.fill((RULE, 0), parts.rule, panel.divider, [0.0; 4]);

        let nav = PanelButton {
            highlight: NAV,
            padding: 0,
            ..PanelButton::default()
        };
        let strong = panel.font(PanelText::Strong);
        let glyph = panel.font(PanelText::GlyphSmall);
        let title = strings::month_title(self.shown.year, self.shown.month);
        let buttons = [
            (
                PREVIOUS,
                parts.previous,
                ButtonContent::Glyph(Label::new(CHEVRON_LEFT, glyph)),
            ),
            (TITLE, parts.title, ButtonContent::Text(Label::new(&title, strong))),
            (NEXT, parts.next, ButtonContent::Glyph(Label::new(CHEVRON_RIGHT, glyph))),
        ];
        for (id, r, content) in &buttons {
            panel_button(&mut frame, &ctx, *id, *r, content, &nav);
        }

        let grid = self.grid();
        calendar(&mut frame, &ctx, DAYS, parts.grid, &grid, Some(self.highlight));
        // The week numbers' anchors, over the numbers the grid drew in its week column.
        let cell_h = parts.grid.size.h / 7;
        for row in 0..6 {
            let at = rect(
                parts.grid.loc.x,
                parts.grid.loc.y + (row as i32 + 1) * cell_h,
                WEEK_COLUMN,
                cell_h,
            );
            frame.fill((week_id(row), 0), at, NONE, [0.0; 4]);
        }
        frame
    }

    fn activate(&mut self, _cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let cell = (0..42).find(|index| cell_id(DAYS, *index) == widget);
        match how {
            // A click, or Enter on a button a click left focused.
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            }
            | PanelActivation::Key(_) => match widget {
                PREVIOUS => self.turn_to(self.shown.previous()),
                NEXT => self.turn_to(self.shown.next()),
                TITLE => self.go_to(self.today),
                _ => {
                    let clicked = matches!(how, PanelActivation::Click { .. });
                    if let Some(date) = cell
                        .filter(|_| clicked)
                        .and_then(|index| cell_date(&self.grid(), index))
                    {
                        self.go_to(date);
                    }
                }
            },
            // The wheel over the grid turns the month: down (towards the user) the next.
            PanelActivation::Wheel { dy, .. } if cell.is_some() && dy != 0.0 => {
                let month = if dy > 0.0 {
                    self.shown.next()
                } else {
                    self.shown.previous()
                };
                self.turn_to(month);
            }
            _ => {}
        }
        Vec::new()
    }

    fn key(&mut self, _cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        if key.mods.ctrl || key.mods.alt || key.mods.logo || key.mods.shift {
            return (false, Vec::new());
        }
        match key.modified {
            Keysym::Left | Keysym::KP_Left => self.step(-1),
            Keysym::Right | Keysym::KP_Right => self.step(1),
            Keysym::Up | Keysym::KP_Up => self.step(-7),
            Keysym::Down | Keysym::KP_Down => self.step(7),
            Keysym::Page_Up | Keysym::KP_Page_Up => self.turn_to(self.shown.previous()),
            Keysym::Page_Down | Keysym::KP_Page_Down => self.turn_to(self.shown.next()),
            Keysym::Home | Keysym::KP_Home => self.go_to(self.today),
            _ => return (false, Vec::new()),
        }
        (true, Vec::new())
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        let today = local_date(&world.wall);
        let changed = today != self.today || self.see(&world.wall);
        self.today = today;
        changed
    }

    /// Seconds while open: the time line ticks each second (A15).
    fn wall_wants(&self, _cx: &Cx<'_>) -> WallWants {
        WallWants {
            seconds: true,
            at_unix_ms: None,
        }
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let (day, percent, _) = year_texts(&cx.now);
        let header = strings::full_date(self.today);
        let mut anchors = vec![
            // The first: a popup's kind in `panel-layout` (L31).
            AnchorSpec::surface("calendar").label(header.clone()),
            AnchorSpec::widget("calendar:header", HEADER).label(header),
            AnchorSpec::widget("calendar:month", TITLE).label(strings::month_title(self.shown.year, self.shown.month)),
            AnchorSpec::widget("calendar:previous", PREVIOUS),
            AnchorSpec::widget("calendar:next", NEXT),
            AnchorSpec::widget("calendar:time", TIME).label(time_text(&cx.now)),
            AnchorSpec::widget("calendar:year", YEAR).label(format!("{day}, {percent}")),
        ];
        let (days, weeks) = self.grid();
        anchors.extend(weeks.iter().enumerate().map(|(row, week)| {
            AnchorSpec::widget(format!("calendar:week:{week}"), week_id(row)).label(week.to_string())
        }));
        anchors.extend(days.iter().flatten().enumerate().map(|(index, day)| {
            AnchorSpec::widget(format!("calendar:day:{}", day.date), cell_id(DAYS, index))
                .label(day.date.day().to_string())
                .state(AnchorState {
                    selected: day.selected,
                    ..AnchorState::default()
                })
        }));
        anchors
    }
}

#[cfg(test)]
mod tests {
    use chrono::Weekday;

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{
            component::PopupId,
            host::Band,
            testkit::{PanelHarness, OUT},
        },
        ui::kit::widgets::calendar::cell_index,
    };

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn month(year: i32, month: u32) -> Month {
        Month { year, month }
    }

    #[test]
    fn grid_starts_monday_and_has_6_rows() {
        // February 2021 starts on a Monday and fills exactly four weeks: its 1st is the first
        // cell, and two weeks of March follow.
        let (days, weeks) = month_grid(month(2021, 2), date(2021, 2, 1));
        assert_eq!(days.len(), 6);
        assert!(days.iter().all(|row| row[0].date.weekday() == Weekday::Mon));
        assert_eq!(days[0][0].date, date(2021, 2, 1));
        assert_eq!(days[4][0].date, date(2021, 3, 1));
        assert!(!days[4][0].in_month && !days[5][6].in_month);
        assert_eq!(weeks, [5, 6, 7, 8, 9, 10]);
        // February 2026 starts on a Sunday: the grid starts on Monday 26 January.
        let (days, weeks) = month_grid(month(2026, 2), date(2026, 2, 1));
        assert_eq!(days[0][0].date, date(2026, 1, 26));
        assert_eq!(days[0][6].date, date(2026, 2, 1));
        assert!(days[0][6].in_month && !days[0][5].in_month);
        assert_eq!(weeks, [5, 6, 7, 8, 9, 10]);
        // September 2026, the fixture's: weeks 36 to 41, the 27th in week 39.
        let (days, weeks) = month_grid(month(2026, 9), date(2026, 9, 27));
        assert_eq!(weeks, [36, 37, 38, 39, 40, 41]);
        assert_eq!(cell_index(&(days, weeks), date(2026, 9, 27)), Some(3 * 7 + 6));
    }

    #[test]
    fn the_highlight_walks_across_months_and_pages_keep_its_day() {
        let mut popup = CalendarPopup::new(date(2026, 9, 27));
        assert_eq!((popup.shown, popup.highlight), (month(2026, 9), date(2026, 9, 27)));
        // Four weeks down leaves September: October shows.
        popup.step(7);
        popup.step(7);
        assert_eq!((popup.shown, popup.highlight), (month(2026, 10), date(2026, 10, 11)));
        popup.step(-11);
        assert_eq!((popup.shown, popup.highlight), (month(2026, 9), date(2026, 9, 30)));
        // The 31st of a month becomes the last day of a shorter one.
        popup.go_to(date(2027, 1, 31));
        popup.turn_to(popup.shown.next());
        assert_eq!(popup.highlight, date(2027, 2, 28));
        popup.turn_to(popup.shown.previous().previous());
        assert_eq!((popup.shown, popup.highlight), (month(2026, 12), date(2026, 12, 28)));
        // Home: today, in its month.
        popup.go_to(popup.today);
        assert_eq!((popup.shown, popup.highlight), (month(2026, 9), date(2026, 9, 27)));
        // Only the highlighted day is selected, and today keeps its own mark.
        let grid = popup.grid();
        let selected: Vec<NaiveDate> = grid.0.iter().flatten().filter(|d| d.selected).map(|d| d.date).collect();
        assert_eq!(selected, [date(2026, 9, 27)]);
    }

    #[test]
    fn a_new_day_changes_the_header() {
        let mut world = World::new(Default::default(), Default::default());
        world.wall = crate::panel::fixtures::wall(std::time::Duration::ZERO);
        let mut popup = CalendarPopup::new(local_date(&world.wall));
        popup.see(&world.wall);
        assert!(!popup.wall_changed(&world));
        // A second changes the time line; the year block's text and the date do not change.
        world.wall.unix_ms += 1000;
        assert!(popup.wall_changed(&world));
        assert_eq!(popup.year.1, "73.9%");
        assert!(!popup.wall_changed(&world));
        world.wall.unix_ms += 10 * 3600 * 1000;
        assert!(popup.wall_changed(&world));
        assert_eq!(popup.today, date(2026, 9, 28));
    }

    #[test]
    fn the_clock_opens_the_calendar_above_itself() {
        // PN-8 in process: the clock at 2026-09-27 14:05:10 UTC.
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the calendar");
        h.set_wall_clock(crate::panel::fixtures::UNIX_MS, 0);
        h.click("clock");
        assert!(h.state.panel.host.is_open(Band::Popup, None));
        assert_eq!(
            h.state.panel.ui.popup.as_ref().map(|open| open.popup.id()),
            Some(PopupId::Calendar)
        );
        let (output, card) = h.anchor("calendar");
        assert_eq!(output, OUT);
        assert_eq!(card.label.as_deref(), Some("Sunday 27 September 2026"));
        assert_eq!(card.rect.size.w, WIDTH);
        // Above the clock (KDE style), inside the output.
        let (_, clock) = h.anchor("clock");
        assert!(clock.state.open);
        assert!(card.rect.loc.y + card.rect.size.h <= clock.rect.loc.y);
        assert!(card.rect.loc.x + card.rect.size.w <= 1280);
        assert_eq!(
            h.anchor("calendar:header").1.label.as_deref(),
            Some("Sunday 27 September 2026")
        );
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("September 2026"));
        assert_eq!(h.anchor("calendar:time").1.label.as_deref(), Some("14:05:10"));
        assert_eq!(
            h.anchor("calendar:year").1.label.as_deref(),
            Some("Day 270 of 365, 73.9%")
        );
        // Open, it asks for seconds and the time line ticks; closed, the clock is back to minutes.
        assert_eq!(
            h.state.panel.clock.resolution(),
            crate::ui::kit::time::Resolution::Second
        );
        h.advance(std::time::Duration::from_secs(1));
        assert_eq!(h.anchor("calendar:time").1.label.as_deref(), Some("14:05:11"));
        let keys: Vec<String> = h.anchors().into_iter().map(|(_, anchor)| anchor.key).collect();
        for week in 36..=41 {
            assert!(
                keys.contains(&format!("calendar:week:{week}")),
                "week {week} in {keys:?}"
            );
        }
        let (_, today) = h.anchor("calendar:day:2026-09-27");
        assert!(today.state.selected);
        assert_eq!(today.label.as_deref(), Some("27"));
        let (_, week) = h.anchor("calendar:week:39");
        assert_eq!(week.rect.loc.y, today.rect.loc.y, "the 27th is in week 39");
        assert!(week.rect.loc.x < today.rect.loc.x);

        // The popup takes the keyboard when the host is next flushed (KIT.8's focus refresh).
        h.turn();
        // Page Down shows October, the highlight on its 27th.
        h.key("Page_Down");
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("October 2026"));
        assert!(h.anchor("calendar:day:2026-10-27").1.state.selected);
        // Home is back to today; the arrows walk the days.
        h.key("Page_Up");
        h.key("Page_Up");
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("August 2026"));
        h.click("calendar:month");
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("September 2026"));
        // The click left the focus on the button: the first arrow brings it to the grid (its
        // ring on the highlighted day), the next ones walk.
        h.key("Down");
        assert!(h.anchor("calendar:day:2026-09-27").1.state.selected);
        h.key("Down");
        h.key("Right");
        assert!(h.anchor("calendar:day:2026-10-05").1.state.selected);
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("October 2026"));
        h.key("Home");
        h.key("Home");
        assert!(h.anchor("calendar:day:2026-09-27").1.state.selected);
        // A click highlights a day; the wheel turns the month.
        h.click("calendar:day:2026-09-03");
        assert!(h.anchor("calendar:day:2026-09-03").1.state.selected);
        assert!(!h.anchor("calendar:day:2026-09-27").1.state.selected);
        h.click("calendar:next");
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("October 2026"));
        assert!(h.anchor("calendar:day:2026-10-03").1.state.selected);

        // Escape closes it, and the clock is no longer open.
        h.key("Escape");
        assert!(!h.state.panel.host.is_open(Band::Popup, None));
        assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key == "calendar"));
        assert!(!h.anchor("clock").1.state.open);

        // A second click on the clock opens it again; a third closes it.
        h.click("clock");
        assert_eq!(h.anchor("calendar:month").1.label.as_deref(), Some("September 2026"));
        h.click("clock");
        assert!(!h.state.panel.host.is_open(Band::Popup, None));
    }
}
