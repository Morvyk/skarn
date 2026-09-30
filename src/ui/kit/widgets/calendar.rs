//! The calendar grid (02 §12.9): a month as six weeks of seven days, Monday first ([UX] §4.1),
//! with the ISO week number of each row. The popup around it (the month's title, the arrows that
//! change it) is the clock's (CMP.3).
//!
//! The 42 cells keep their places (and their render elements) from one month to the next: a cell
//! is known by its index, row by row, and only its text and colours change. The grid is one focus
//! stop whose cells the keyboard walks by index like a virtual grid's ([`super::grid`]): the owner
//! maps the selected index to a date ([`cell_date`]) and passes it back as `focus`.

// The clock's calendar popup lays out with it (CMP.3).
#![allow(dead_code)]

use chrono::{Datelike, Duration, NaiveDate};
use smithay::input::pointer::CursorIcon;

use super::{grid::VirtualArea, radii, Ctx, OFF};
use crate::ui::kit::{faded, inset, rect, Align, Frame, Rect, TextStyle, WidgetId};

/// A month of a year.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Month {
    pub year: i32,
    /// 1..=12.
    pub month: u32,
}

impl Month {
    /// The month `date` is in.
    pub fn of(date: NaiveDate) -> Month {
        Month {
            year: date.year(),
            month: date.month(),
        }
    }

    /// The month after this one.
    pub fn next(self) -> Month {
        match self.month {
            12 => Month {
                year: self.year + 1,
                month: 1,
            },
            month => Month {
                month: month + 1,
                ..self
            },
        }
    }

    /// The month before this one.
    pub fn previous(self) -> Month {
        match self.month {
            1 => Month {
                year: self.year - 1,
                month: 12,
            },
            month => Month {
                month: month - 1,
                ..self
            },
        }
    }

    /// Its first day; `None` for a month out of chrono's range or not in 1..=12.
    pub fn first(self) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(self.year, self.month, 1)
    }
}

/// One day of the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayCell {
    pub date: NaiveDate,
    /// Whether it is in the month shown (else the end of the one before or the start of the one
    /// after, drawn dimmed).
    pub in_month: bool,
    pub today: bool,
    /// Set by the owner (a day picked); [`month_grid`] selects none.
    pub selected: bool,
}

/// Six weeks of seven days and the ISO week number of each.
pub type MonthGrid = ([[DayCell; 7]; 6], [u32; 6]);

/// Six rows of seven days, Monday first ([UX] §4.1), starting with the week that holds the
/// month's first day, and the ISO week number of each row. A month out of chrono's range gives
/// the weeks from its nearest representable day.
pub fn month_grid(month: Month, today: NaiveDate) -> MonthGrid {
    let first = month
        .first()
        .unwrap_or(if month.year < 0 { NaiveDate::MIN } else { NaiveDate::MAX });
    let back = i64::from(first.weekday().num_days_from_monday());
    let start = first.checked_sub_signed(Duration::days(back)).unwrap_or(first);
    let mut weeks = [0; 6];
    let days: [[DayCell; 7]; 6] = std::array::from_fn(|row| {
        std::array::from_fn(|column| {
            let offset = Duration::days((row * 7 + column) as i64);
            let date = start.checked_add_signed(offset).unwrap_or(NaiveDate::MAX);
            DayCell {
                date,
                in_month: date.year() == month.year && date.month() == month.month,
                today: date == today,
                selected: false,
            }
        })
    });
    for (week, row) in weeks.iter_mut().zip(&days) {
        *week = row[0].date.iso_week().week();
    }
    (days, weeks)
}

/// The date of cell `index` (row by row, 0..42).
pub fn cell_date(grid: &MonthGrid, index: usize) -> Option<NaiveDate> {
    grid.0.get(index / 7).map(|row| row[index % 7].date)
}

/// The index of `date`'s cell, if the grid shows it.
pub fn cell_index(grid: &MonthGrid, date: NaiveDate) -> Option<usize> {
    grid.0.iter().flatten().position(|cell| cell.date == date)
}

/// The id of cell `index` of calendar `id`, which a click on it reports.
pub fn cell_id(id: WidgetId, index: usize) -> WidgetId {
    id.wrapping_add(1 + index as u64)
}

/// The week column's width.
pub const WEEK_COLUMN: i32 = 36;
/// The gap between the week column and the first day column.
pub const WEEK_GAP: i32 = 6;
/// A day cell's size.
pub const CELL: (i32, i32) = (32, 30);
/// The calendar's size at the default cells: the header row and six weeks.
pub const CALENDAR_SIZE: (i32, i32) = (WEEK_COLUMN + WEEK_GAP + 7 * CELL.0, 7 * CELL.1);

/// The weekday headings, Monday first.
// English, as the week column's "W"; the clock's strings may pass their own later (CMP.3).
const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];

/// Part numbers: the header's (the "W", then the weekdays), the week numbers, the focus ring,
/// then three per cell (its fill, its hover, its number).
const PART_W: u8 = 0;
const PART_WEEKDAYS: u8 = 1;
const PART_WEEKS: u8 = 8;
const PART_FOCUS: u8 = 14;
const PART_FOCUS_GAP: u8 = 15;
const PART_CELLS: u8 = 16;

/// The calendar in `r`: a header row ("W" in the accent colour and the weekdays), then the six
/// weeks, each with its number (accent-coloured) in a 36 px column, a 6 px gap and its days in
/// cells sharing the rest of the width, 2 px apart. Today is filled with the accent, its number bold in `on_accent`; a selected day is
/// filled with `active`; days outside the month are dimmed to half. The day `focus` (the
/// keyboard's) has a ring while the focus ring shows.
pub fn calendar(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, grid: &MonthGrid, focus: Option<NaiveDate>) {
    let theme = ctx.theme;
    let cell_w = ((r.size.w - WEEK_COLUMN - WEEK_GAP) / 7).max(1);
    let cell_h = (r.size.h / 7).max(1);
    let (x0, y0) = (r.loc.x + WEEK_COLUMN + WEEK_GAP, r.loc.y + cell_h);
    let cell = |index: usize| {
        let (row, column) = ((index / 7) as i32, (index % 7) as i32);
        rect(x0 + column * cell_w, y0 + row * cell_h, cell_w, cell_h)
    };
    let body = theme.font(TextStyle::Body);
    let strong = theme.font(TextStyle::Strong);
    let caption = theme.font(TextStyle::Caption);

    frame.text(
        (id, PART_W),
        rect(r.loc.x, r.loc.y, WEEK_COLUMN, cell_h),
        "W",
        theme.font(TextStyle::Heading),
        theme.accent,
        Align::Centre,
    );
    for (column, name) in WEEKDAYS.iter().enumerate() {
        let at = rect(x0 + column as i32 * cell_w, r.loc.y, cell_w, cell_h);
        frame.text(
            (id, PART_WEEKDAYS + column as u8),
            at,
            name,
            caption,
            theme.text_dim,
            Align::Centre,
        );
    }
    for (row, week) in grid.1.iter().enumerate() {
        let at = rect(r.loc.x, y0 + row as i32 * cell_h, WEEK_COLUMN, cell_h);
        let text = week.to_string();
        frame.text(
            (id, PART_WEEKS + row as u8),
            at,
            &text,
            caption,
            theme.accent,
            Align::Centre,
        );
    }

    let days = rect(x0, y0, cell_w * 7, cell_h * 6);
    frame.stop(id, days);
    frame.virtuals.push(VirtualArea {
        id,
        count: 42,
        columns: 7,
        row: cell_h,
        gap: 0,
        viewport_h: days.size.h,
        offset: 0,
    });

    // The focus ring: a ring of the text colour with a gap of the card's around the day's fill,
    // moved to the focused day, transparent while it shows nowhere.
    let focused = focus
        .filter(|_| ctx.focus_ring(id))
        .and_then(|date| cell_index(grid, date));
    let radius = theme.control_radius.min(cell_h / 2) as f32;
    let ring = cell(focused.unwrap_or(0));
    let (outer, gap) = match focused {
        Some(_) => (theme.text.with_alpha(153), theme.card),
        None => (OFF, OFF),
    };
    frame.fill((id, PART_FOCUS), ring, outer, radii(radius + 2.0));
    frame.fill((id, PART_FOCUS_GAP), inset(ring, 2), gap, radii(radius));

    for (index, day) in grid.0.iter().flatten().enumerate() {
        let at = cell(index);
        let part = PART_CELLS + 3 * index as u8;
        let hit = cell_id(id, index);
        let fill = if day.today {
            theme.accent
        } else if day.selected {
            theme.active
        } else {
            OFF
        };
        // One pixel each side: 2 px between neighbours.
        let dot = inset(at, 1);
        frame.fill((id, part), dot, fill, radii(radius));
        let hover = if ctx.hovered(hit) {
            theme.hover_overlay(ctx.pressed(hit))
        } else {
            OFF
        };
        frame.fill((id, part + 1), dot, hover, radii(radius));
        let (font, color) = if day.today {
            (strong, theme.on_accent)
        } else if day.in_month {
            (body, theme.text)
        } else {
            (body, faded(theme.text_dim, 0.5))
        };
        let number = day.date.day().to_string();
        frame.text((id, part + 2), at, &number, font, color, Align::Centre);
        frame.hit(hit, at, CursorIcon::Pointer);
    }
}

#[cfg(test)]
mod tests {
    use chrono::Weekday;

    use super::*;
    use crate::{
        decor::DecorationsConfig,
        ui::kit::{
            nav::{self, Direction, NavKey},
            widget_id, Prim, Theme, WidgetState,
        },
    };

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn month(year: i32, month: u32) -> Month {
        Month { year, month }
    }

    /// The week numbers of `month` and whether its rows start on a Monday.
    fn weeks(year: i32, m: u32) -> [u32; 6] {
        let (days, weeks) = month_grid(month(year, m), date(2000, 1, 1));
        assert!(days.iter().all(|row| row[0].date.weekday() == Weekday::Mon));
        weeks
    }

    #[test]
    fn iso_weeks_cross_the_year_boundaries() {
        // December 2020 starts on a Tuesday: its grid starts on Monday 30 November (week 49),
        // and 2020-12-28 starts week 53; 2021-01-04 is week 1.
        assert_eq!(weeks(2020, 12), [49, 50, 51, 52, 53, 1]);
        let (days, _) = month_grid(month(2020, 12), date(2000, 1, 1));
        assert_eq!(days[0][0].date, date(2020, 11, 30));
        assert_eq!(days[4][0].date, date(2020, 12, 28));
        assert_eq!(days[5][0].date, date(2021, 1, 4));
        // January 2021 starts in week 53 of 2020 (Friday the 1st).
        assert_eq!(weeks(2021, 1), [53, 1, 2, 3, 4, 5]);
        // 2026 has 53 weeks too: 2026-12-28 is in week 53.
        assert_eq!(weeks(2026, 12), [49, 50, 51, 52, 53, 1]);
        let (days, _) = month_grid(month(2026, 12), date(2000, 1, 1));
        assert_eq!(days[4][0].date, date(2026, 12, 28));
        // A month starting on a Monday starts in its first row's first cell.
        let (days, weeks) = month_grid(month(2026, 6), date(2000, 1, 1));
        assert_eq!(days[0][0].date, date(2026, 6, 1));
        assert_eq!(weeks[0], 23);
    }

    #[test]
    fn leap_years_have_a_29th_of_february() {
        let in_month = |year, m| {
            let (days, _) = month_grid(month(year, m), date(2000, 1, 1));
            days.iter().flatten().filter(|day| day.in_month).count()
        };
        assert_eq!(in_month(2024, 2), 29);
        assert_eq!(in_month(2023, 2), 28);
        assert_eq!(in_month(2000, 2), 29);
        assert_eq!(in_month(1900, 2), 28);
        assert_eq!(in_month(2026, 9), 30);
        let (days, _) = month_grid(month(2024, 2), date(2000, 1, 1));
        // Thursday 1 February 2024: three days of January before it, dimmed.
        assert_eq!(days[0][3].date, date(2024, 2, 1));
        assert!(!days[0][2].in_month && days[0][3].in_month);
        let last = cell_index(&(days, [0; 6]), date(2024, 2, 29)).unwrap();
        assert!(days[last / 7][last % 7].in_month);
        assert!(!days[(last + 1) / 7][(last + 1) % 7].in_month, "1 March");
        // Consecutive days all the way.
        let dates: Vec<NaiveDate> = days.iter().flatten().map(|day| day.date).collect();
        assert!(dates.windows(2).all(|pair| pair[1] - pair[0] == Duration::days(1)));
    }

    #[test]
    fn today_is_marked_once_even_outside_the_month() {
        let today = date(2026, 9, 27);
        let (days, _) = month_grid(month(2026, 9), today);
        let marked: Vec<NaiveDate> = days
            .iter()
            .flatten()
            .filter(|day| day.today)
            .map(|day| day.date)
            .collect();
        assert_eq!(marked, [today]);
        // October's grid starts in September's last week (Monday the 28th): a today there shows,
        // not in the month; the 27th is not in it at all.
        assert!(month_grid(month(2026, 10), today)
            .0
            .iter()
            .flatten()
            .all(|day| !day.today));
        let (days, _) = month_grid(month(2026, 10), date(2026, 9, 29));
        let cell = days.iter().flatten().find(|day| day.today).expect("today shows");
        assert!(!cell.in_month);
        assert!(days.iter().flatten().all(|day| !day.selected));
        // Months step over the year's ends.
        assert_eq!(month(2026, 12).next(), month(2027, 1));
        assert_eq!(month(2027, 1).previous(), month(2026, 12));
        assert_eq!(Month::of(today), month(2026, 9));
    }

    #[test]
    fn the_calendar_draws_today_in_the_accent_and_walks_its_days_by_index() {
        let theme = Theme::new(&DecorationsConfig::default(), 1);
        let today = date(2026, 9, 27);
        let grid = month_grid(month(2026, 9), today);
        let id = widget_id("calendar");
        let draw = |state: &WidgetState, focus| {
            let ctx = Ctx { theme: &theme, state };
            let mut frame = Frame::new((300, 220).into());
            calendar(
                &mut frame,
                &ctx,
                id,
                rect(0, 0, CALENDAR_SIZE.0, CALENDAR_SIZE.1),
                &grid,
                focus,
            );
            frame
        };
        let idle = draw(&WidgetState::default(), None);
        let focused_state = WidgetState {
            focused: Some(id),
            focus_visible: true,
            ..WidgetState::default()
        };
        let focused = draw(&focused_state, Some(date(2026, 9, 1)));
        // The same primitives in both, in the same order.
        let keys = |frame: &Frame| frame.prims.iter().map(Prim::key).collect::<Vec<_>>();
        assert_eq!(keys(&idle), keys(&focused));
        assert_eq!(idle.hits.len(), 42);
        assert_eq!(idle.stops.len(), 1);

        // Today (Sunday the 27th, in the fourth week's last column) is filled with the accent.
        let index = cell_index(&grid, today).unwrap();
        assert_eq!(index, 27);
        let fill = idle.prims.iter().find_map(|prim| match prim {
            Prim::Fill { key, color, rect, .. } if *key == (id, PART_CELLS + 3 * index as u8) => Some((*color, *rect)),
            _ => None,
        });
        assert_eq!(
            fill,
            Some((theme.accent, inset(rect(36 + 6 + 6 * 32, 30 + 3 * 30, 32, 30), 1)))
        );
        let number = idle.prims.iter().find_map(|prim| match prim {
            Prim::Text { key, text, color, .. } if *key == (id, PART_CELLS + 3 * index as u8 + 2) => {
                Some((text.clone(), *color))
            }
            _ => None,
        });
        assert_eq!(number, Some(("27".to_owned(), theme.on_accent)));
        assert_eq!(cell_date(&grid, index), Some(today));
        assert_eq!(
            idle.hit_at((42.0 + 6.0 * 32.0 + 5.0, 30.0 * 4.0 + 5.0).into())
                .map(|hit| hit.id),
            Some(cell_id(id, 27))
        );

        // The keyboard walks the days by index: from the 1st (index 1), Down is the 8th.
        let mut state = focused_state.clone();
        state.selected.insert(id, 1);
        assert!(nav::navigate(&focused, &mut state, NavKey::Arrow(Direction::Down)));
        assert_eq!(
            state.selected(id).and_then(|index| cell_date(&grid, index)),
            Some(date(2026, 9, 8))
        );
        assert!(nav::navigate(&focused, &mut state, NavKey::Last));
        assert_eq!(state.selected(id), Some(41));
    }
}
