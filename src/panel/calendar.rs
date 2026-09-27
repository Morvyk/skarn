//! The calendar popup (03 §6.9, UX §4, C22: "very standard"), which the clock opens above itself:
//! today's full date, a row to turn the months, and the kit's month grid ([`calendar`]) with ISO
//! week numbers, Monday first.
//!
//! ```text
//! ┌ 300 ───────────────────────────────┐
//! │      Sunday 27 September 2026      │  subtext
//! │ [‹]   September 2026   [›] [Today] │  28 tall; the title returns to today's month
//! │  W  Mo Tu We Th Fr Sa Su           │
//! │ 36  31  1  2  3  4  5  6           │  six weeks, always
//! │ …                                  │
//! └────────────────────────────────────┘
//! ```
//!
//! One day is highlighted (`card_active`): today when it opens, then the one clicked or walked to
//! with the arrows, which cross into the next or previous month and show it. Page Up and Down and
//! the wheel over the grid turn the month (the highlight keeps its day of the month, cut to the
//! month's length), Home and the Today button go back to today, Escape closes. The grid is one
//! focus stop (KIT.12): the kit walks its cells by index, and the arrows, Page Up and Down and
//! Home reach [`CalendarPopup`] as keys that moved no focus, so the popup keeps the highlighted
//! date and gives it to the grid as its focus (after a click, the first arrow only brings the focus
//! back to the grid). Clicking a day highlights it; there are no events.
//!
//! The popup lists the anchors 04 §2.2 names: `calendar` (the surface, labelled with the header),
//! `calendar:day:<date>` (labelled with the day's number, `selected` when highlighted) and
//! `calendar:week:<n>`, with the header, the title and the three buttons.

use chrono::{Datelike, Duration, NaiveDate};
use smithay::{
    input::keyboard::Keysym,
    utils::{Logical, Size},
};

use super::{
    clock::local_date,
    component::{Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    host::{AnchorSpec, AnchorState, MouseButton},
    strings,
    theme::PanelText,
};
use crate::{
    decor::Rgba,
    ui::{
        kit::{
            layout::LayoutCx,
            rect, widget_id,
            widgets::{
                calendar::{calendar, cell_date, cell_id, month_grid, Month, MonthGrid, WEEK_COLUMN},
                row::{panel_button, ButtonContent, Label, PanelButton},
                Ctx,
            },
            Align, Frame, Rect, WidgetId,
        },
        UiKey,
    },
};

/// The card's width (03 §6.9).
pub const WIDTH: i32 = 300;
/// The room around the content, and between its rows.
const PADDING: i32 = 12;
const ROW_GAP: i32 = 8;
/// The navigation row's height, and the square arrows' side.
const NAV: i32 = 28;
/// Between the navigation row's buttons.
const NAV_GAP: i32 = 4;
/// The Today button's room either side of its text.
const TODAY_PADDING: i32 = 10;
/// A day cell (the grid's header row is one more of these).
const CELL: (i32, i32) = (34, 28);
/// The grid: the week column and seven days, the header row and six weeks.
const GRID: (i32, i32) = (WEEK_COLUMN + 7 * CELL.0, 7 * CELL.1);

const CARD: WidgetId = widget_id("calendar/card");
const HEADER: WidgetId = widget_id("calendar/header");
const TITLE: WidgetId = widget_id("calendar/title");
const PREVIOUS: WidgetId = widget_id("calendar/previous");
const NEXT: WidgetId = widget_id("calendar/next");
const TODAY: WidgetId = widget_id("calendar/today");
/// The grid; its cells are [`cell_id`]s of it.
const DAYS: WidgetId = widget_id("calendar/days");
/// The week numbers' anchors, one per row.
const WEEKS: WidgetId = widget_id("calendar/weeks");

/// A transparent fill: a week number's anchor, which the kit's grid draws in its own widget.
const NONE: Rgba = Rgba::rgba(0, 0, 0, 0);

/// The anchor widget of the week number in row `row`.
fn week_id(row: usize) -> WidgetId {
    WEEKS.wrapping_add(row as u64)
}

/// The day of `month` numbered as `day`, cut to the month's length.
fn same_day_in(month: Month, day: u32) -> Option<NaiveDate> {
    let first = month.first()?;
    let last = month.next().first().map_or(31, |next| (next - Duration::days(1)).day());
    first.with_day(day.min(last))
}

/// The calendar popup (see the module documentation).
#[derive(Debug)]
pub struct CalendarPopup {
    /// The local date, as of the last tick.
    today: NaiveDate,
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
            shown: Month::of(today),
            highlight: today,
        }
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

    /// Where its parts go in a card `width` wide: the header, the previous and next arrows, the
    /// title, the Today button and the grid.
    fn parts(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) -> Parts {
        let header_h = cx.theme.line(PanelText::Body);
        let header = rect(PADDING, PADDING, width - 2 * PADDING, header_h);
        let y = header.loc.y + header_h + ROW_GAP;
        let today_font = cx.theme.font(PanelText::Body);
        let today_w = lcx.measure.width(strings::CALENDAR_TODAY, today_font) + 2 * TODAY_PADDING;
        let today = rect(width - PADDING - today_w, y, today_w, NAV);
        let next = rect(today.loc.x - NAV_GAP - NAV, y, NAV, NAV);
        let previous = rect(PADDING, y, NAV, NAV);
        let title_x = previous.loc.x + NAV + NAV_GAP;
        let title = rect(title_x, y, next.loc.x - NAV_GAP - title_x, NAV);
        let grid = rect((width - GRID.0) / 2, y + NAV + ROW_GAP, GRID.0, GRID.1);
        Parts {
            header,
            previous,
            title,
            next,
            today,
            grid,
        }
    }
}

/// Where the popup's parts are (card-local).
struct Parts {
    header: Rect,
    previous: Rect,
    title: Rect,
    next: Rect,
    today: Rect,
    grid: Rect,
}

impl PanelPopup for CalendarPopup {
    fn id(&self) -> PopupId {
        PopupId::Calendar
    }

    fn size(&self, cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        let height = PADDING + cx.theme.line(PanelText::Body) + ROW_GAP + NAV + ROW_GAP + GRID.1 + PADDING;
        (WIDTH, height).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let parts = self.parts(cx, lcx, size.w);
        let theme = lcx.theme;
        let ctx = Ctx {
            theme,
            state: lcx.state,
        };
        // No border: the popup's shadow draws its edge, as the menus'.
        frame.fill((CARD, 0), frame.bounds(), theme.card, [theme.radius as f32; 4]);
        frame.text(
            (HEADER, 0),
            parts.header,
            &strings::full_date(self.today),
            cx.theme.font(PanelText::Body),
            theme.text_dim,
            Align::Centre,
        );

        let nav = PanelButton {
            highlight: NAV,
            padding: 0,
            ..PanelButton::default()
        };
        let strong = cx.theme.font(PanelText::Strong);
        let title = strings::month_title(self.shown.year, self.shown.month);
        let buttons = [
            (PREVIOUS, parts.previous, "‹", strong),
            (TITLE, parts.title, title.as_str(), strong),
            (NEXT, parts.next, "›", strong),
            (
                TODAY,
                parts.today,
                strings::CALENDAR_TODAY,
                cx.theme.font(PanelText::Body),
            ),
        ];
        for (id, r, text, font) in buttons {
            panel_button(
                &mut frame,
                &ctx,
                id,
                r,
                &ButtonContent::Text(Label::new(text, font)),
                &nav,
            );
        }

        let grid = self.grid();
        calendar(&mut frame, &ctx, DAYS, parts.grid, &grid, Some(self.highlight));
        // The week numbers' anchors, over the numbers the grid drew in its week column.
        for row in 0..6 {
            let at = rect(
                parts.grid.loc.x,
                parts.grid.loc.y + (row as i32 + 1) * CELL.1,
                WEEK_COLUMN,
                CELL.1,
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
                TITLE | TODAY => self.go_to(self.today),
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
        let changed = today != self.today;
        self.today = today;
        changed
    }

    fn anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let header = strings::full_date(self.today);
        let mut anchors = vec![
            // The first: a popup's kind in `panel-layout` (L31).
            AnchorSpec::surface("calendar").label(header.clone()),
            AnchorSpec::widget("calendar:header", HEADER).label(header),
            AnchorSpec::widget("calendar:month", TITLE).label(strings::month_title(self.shown.year, self.shown.month)),
            AnchorSpec::widget("calendar:previous", PREVIOUS),
            AnchorSpec::widget("calendar:next", NEXT),
            AnchorSpec::widget("calendar:today", TODAY).label(strings::CALENDAR_TODAY),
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
        h.click("calendar:today");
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
