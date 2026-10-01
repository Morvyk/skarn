//! The control centre's clock card (03 §6.8.2): a ring of seconds round the time and the short
//! date, the weekday over the pretty date ("27th September 2026") beside it, and the power
//! button in the corner.
//!
//! The ring's arc is a pure function of the wall time ([`ring_sweep`]): it starts at 12 o'clock
//! and grows clockwise over a minute, and is empty again at :00 (there is no lap to unwind). It
//! is drawn as a [`Shape`], which the painter rasterises once per distinct arc, so the sweep is
//! taken in steps of half a physical pixel of the arc's length ([`ring_steps`]) and the popup asks
//! for a frame exactly when the step changes ([`ring_next_change`]), about twenty times a second at
//! 1.5 times and never while the popup is closed.

use std::time::Duration;

use chrono::{Datelike, NaiveDate};
use skarn_panel_proto::panel::Service;
use smithay::input::pointer::CursorIcon;

use super::{Draw, Part};
use crate::{
    decor::Rgba,
    panel::{clock, strings, theme::PanelText},
    ui::kit::{
        rect,
        shape::{Caps, Paint, Shape},
        widget_id, Align, Font, Rect, WidgetId,
    },
};

/// The ring's outer size and its stroke.
pub const RING: i32 = 136;
pub const STROKE: f32 = 12.0;
/// The power button: a round 28 px, 8 px in from the card's corner.
pub const POWER_SIZE: i32 = 28;
const POWER_INSET: i32 = 8;
/// Room to the card's left edge before the ring, and between the ring and the texts.
const PAD: i32 = 16;
const TEXT_GAP: i32 = 24;

/// The card's parts.
pub const POWER: WidgetId = widget_id("control-centre/power");
pub const CARD: WidgetId = widget_id("control-centre/clock-card");
pub const RING_WIDGET: WidgetId = widget_id("control-centre/ring");
/// The time in the hole (its anchor is the time alone), and the short date under it.
pub const TIME: WidgetId = widget_id("control-centre/time");
const SHORT: WidgetId = widget_id("control-centre/short-date");
const WEEKDAY: WidgetId = widget_id("control-centre/weekday");
/// The pretty date and the week under it.
pub const PRETTY: WidgetId = widget_id("control-centre/pretty-date");
const WEEK: WidgetId = widget_id("control-centre/week");
/// The line at the card's foot that says another program is the session's polkit agent (03 §6.12).
pub const POLKIT: WidgetId = widget_id("control-centre/polkit");
/// Its distance from the card's bottom edge.
const POLKIT_INSET: i32 = 8;
/// The power glyph (`nf-md-power`).
const POWER_GLYPH: &str = "\u{f0425}";
/// The power button's hover: `negative` at 35 % (UX D8).
const HOVER_ALPHA: u8 = 89;

/// The ordinal suffix of a day of the month: `st`, `nd`, `rd`, else `th` (and `th` for 11 to 13).
pub fn ordinal_suffix(day: u32) -> &'static str {
    match (day % 100, day % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    }
}

/// The pretty date (03 §6.8.2): the day with its ordinal, the month and the year, "1st January
/// 2026".
pub fn pretty_date(date: NaiveDate) -> String {
    format!(
        "{}{} {} {}",
        date.day(),
        ordinal_suffix(date.day()),
        strings::month_name(date.month()),
        date.year()
    )
}

/// The milliseconds into the minute `unix_ms` is at. Every zone's offset is a whole number of
/// minutes, so this is the local time's too.
pub fn ms_in_minute(unix_ms: i64) -> i64 {
    unix_ms.rem_euclid(60_000)
}

/// The arc's sweep in degrees at `ms` into the minute: 360 degrees over 60 s from 12 o'clock,
/// empty at :00 (`ms` = 0).
#[cfg_attr(not(test), allow(dead_code))] // The true arc [`ring_drawn`] follows: the tests compare them.
pub fn ring_sweep(ms: i64) -> f32 {
    (ms.rem_euclid(60_000) as f64 / 60_000.0 * 360.0) as f32
}

/// How many steps of half a physical pixel of the mid-line the ring's lap holds at `scale`: what
/// the arc's end is quantised to.
pub fn ring_steps(scale: f64) -> i64 {
    let mid_radius = f64::from(RING as f32 - STROKE) / 2.0;
    (std::f64::consts::TAU * mid_radius * scale.max(0.1) * 2.0)
        .round()
        .max(1.0) as i64
}

/// The sweep drawn at `ms` into the minute: [`ring_sweep`] rounded down to a step of
/// [`ring_steps`], so the shape changes exactly when [`ring_next_change`] says.
pub fn ring_drawn(ms: i64, scale: f64) -> f32 {
    let steps = ring_steps(scale);
    let step = (ms.rem_euclid(60_000) * steps).div_euclid(60_000);
    (step as f64 / steps as f64 * 360.0) as f32
}

/// How long after `ms` into the minute the drawn arc next changes (never less than a
/// millisecond).
pub fn ring_next_change(ms: i64, scale: f64) -> Duration {
    let steps = ring_steps(scale);
    let ms = ms.rem_euclid(60_000);
    let step = (ms * steps).div_euclid(60_000);
    // The first millisecond at which the next step is reached.
    let at = ((step + 1) * 60_000 + steps - 1).div_euclid(steps);
    Duration::from_millis((at - ms).max(1) as u64)
}

/// The power button's rectangle in the card `r`.
pub fn power_rect(r: Rect) -> Rect {
    rect(
        r.loc.x + r.size.w - POWER_INSET - POWER_SIZE,
        r.loc.y + POWER_INSET,
        POWER_SIZE,
        POWER_SIZE,
    )
}

/// The card `r`: the ring and the time in it, the dates beside it and the power button.
pub(super) fn draw(d: &mut Draw<'_, '_, '_>, r: Rect) {
    let theme = d.cx.theme;
    let radius = d.ctx.theme.radius as f32;
    d.frame.fill((CARD, 0), r, theme.card, [radius; 4]);

    // The ring.
    let ring = rect(r.loc.x + PAD, r.loc.y + (r.size.h - RING) / 2, RING, RING);
    let track = Shape::Arc {
        start: 0.0,
        sweep: 360.0,
        width: STROKE,
        caps: Caps::Butt,
        paint: Paint::Solid(theme.divider),
    };
    d.frame.shape((RING_WIDGET, 0), ring, track);
    let sweep = ring_drawn(ms_in_minute(d.unix_ms), d.scale);
    let arc = Shape::Arc {
        start: 0.0,
        sweep,
        width: STROKE,
        caps: Caps::Butt,
        paint: Paint::Solid(theme.accent),
    };
    d.frame.shape((RING_WIDGET, 1), ring, arc);

    // In the hole: the time over the short date.
    let time = d.cx.now.local();
    let (hhmm, short) = if d.cx.now.provisional {
        (String::new(), String::new())
    } else {
        (time.format("%H:%M").to_string(), time.format("%d/%m/%Y").to_string())
    };
    let big = Font {
        bold: true,
        ..theme.font(PanelText::Display(30))
    };
    let caption = theme.font(PanelText::Caption);
    let (big_h, caption_h) = (line(big), line(caption));
    let block = big_h + 2 + caption_h;
    let top = ring.loc.y + (RING - block) / 2;
    d.frame.text(
        (TIME, 0),
        rect(ring.loc.x, top, RING, big_h),
        &hhmm,
        big,
        theme.text,
        Align::Centre,
    );
    d.frame.text(
        (SHORT, 0),
        rect(ring.loc.x, top + big_h + 2, RING, caption_h),
        &short,
        caption,
        theme.subtext,
        Align::Centre,
    );

    // Beside it: the weekday, the pretty date and the ISO week.
    let date = clock::local_date(&d.cx.now);
    let weekday = if d.cx.now.provisional {
        ""
    } else {
        strings::weekday_name(date)
    };
    let pretty = if d.cx.now.provisional {
        String::new()
    } else {
        pretty_date(date)
    };
    let week = if d.cx.now.provisional {
        String::new()
    } else {
        strings::iso_week_label(clock::iso_week(date))
    };
    let body = theme.font(PanelText::Body);
    let bold22 = Font {
        bold: true,
        ..theme.font(PanelText::Display(22))
    };
    let (body_h, date_h) = (line(body), line(bold22));
    let block = body_h + 2 + date_h + 4 + caption_h;
    let x = ring.loc.x + RING + TEXT_GAP;
    // Not under the power button, which takes the top right.
    let w = (r.loc.x + r.size.w - POWER_INSET - x).max(0);
    let mut y = r.loc.y + (r.size.h - block) / 2;
    d.frame.text(
        (WEEKDAY, 0),
        rect(x, y, w, body_h),
        weekday,
        body,
        theme.subtext,
        Align::Start,
    );
    y += body_h + 2;
    d.frame.text(
        (PRETTY, 0),
        rect(x, y, w, date_h),
        &pretty,
        bold22,
        theme.text,
        Align::Start,
    );
    y += date_h + 4;
    d.frame.text(
        (WEEK, 0),
        rect(x, y, w, caption_h),
        &week,
        caption,
        theme.subtext,
        Align::Start,
    );

    // The foot of the card: where another program holds the polkit agent's name, say so. The text
    // is empty otherwise, so the popup's elements are the same in every state (L45).
    let polkit = match d.cx.world.handled_elsewhere(Service::Polkit) {
        Some(line) => strings::polkit_elsewhere(line),
        None => String::new(),
    };
    d.frame.text(
        (POLKIT, 0),
        rect(x, r.loc.y + r.size.h - POLKIT_INSET - caption_h, w, caption_h),
        &polkit,
        caption,
        theme.subtext,
        Align::Start,
    );

    // The power button: a disc that shows `negative` at 35 % under the pointer.
    let button = power_rect(r);
    let hovered = d.ctx.state.hover == Some(POWER);
    let off = Rgba::rgba(0, 0, 0, 0);
    d.frame.fill(
        (POWER, 0),
        button,
        if hovered {
            theme.negative.with_alpha(HOVER_ALPHA)
        } else {
            off
        },
        [POWER_SIZE as f32 / 2.0; 4],
    );
    let glyph = theme.font(PanelText::Glyph);
    d.frame.text(
        (POWER, 1),
        rect(
            button.loc.x,
            button.loc.y + (POWER_SIZE - line(glyph)) / 2,
            POWER_SIZE,
            line(glyph),
        ),
        POWER_GLYPH,
        glyph,
        theme.text,
        Align::Centre,
    );
    d.frame.hit(POWER, button, CursorIcon::Pointer);
    d.frame.stop(POWER, button);
    d.parts.insert(POWER, Part::Power);
}

/// The height of a line of `font`.
pub(super) fn line(font: Font) -> i32 {
    (font.size * crate::ui::kit::LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn ordinal_suffixes() {
        let suffixes: Vec<(u32, &str)> = [1, 2, 3, 4, 11, 12, 13, 21, 22, 23, 31]
            .into_iter()
            .map(|day| (day, ordinal_suffix(day)))
            .collect();
        assert_eq!(
            suffixes,
            [
                (1, "st"),
                (2, "nd"),
                (3, "rd"),
                (4, "th"),
                (11, "th"),
                (12, "th"),
                (13, "th"),
                (21, "st"),
                (22, "nd"),
                (23, "rd"),
                (31, "st"),
            ]
        );
        assert_eq!(ordinal_suffix(20), "th");
        assert_eq!(ordinal_suffix(30), "th");
        assert_eq!(pretty_date(date(2026, 1, 1)), "1st January 2026");
        assert_eq!(pretty_date(date(2026, 9, 27)), "27th September 2026");
        assert_eq!(pretty_date(date(2026, 3, 12)), "12th March 2026");
    }

    #[test]
    fn ring_sweep_and_snap() {
        // Empty at :00, a quarter at :15, three quarters at :45, and just short of the lap
        // before the next :00, where it is empty again.
        assert_eq!(ring_sweep(0), 0.0);
        assert_eq!(ring_sweep(15_000), 90.0);
        assert_eq!(ring_sweep(45_000), 270.0);
        assert!(ring_sweep(59_999) > 359.9 && ring_sweep(59_999) < 360.0);
        assert_eq!(ring_sweep(60_000), 0.0);
        assert_eq!(ms_in_minute(1_790_517_910_000), 10_000);
        assert_eq!(ms_in_minute(-1), 59_999);

        // The drawn arc never runs ahead of the true one, is empty at :00 and moves in steps.
        for scale in [1.0, 1.5, 2.0] {
            assert_eq!(ring_drawn(0, scale), 0.0);
            assert_eq!(ring_drawn(60_000, scale), 0.0);
            let mut previous = 0.0;
            let mut changes = 0;
            for ms in (0..60_000).step_by(10) {
                let drawn = ring_drawn(ms, scale);
                assert!(
                    drawn <= ring_sweep(ms) + 1e-3 && drawn >= previous,
                    "{ms} ms at {scale}"
                );
                if drawn != previous {
                    changes += 1;
                }
                previous = drawn;
            }
            // About twenty a second at 1.5 times: 0.5 px of a 390 px lap at 1.5 is 1170 steps.
            let steps = ring_steps(scale);
            assert!(
                changes as i64 <= steps && changes as i64 >= steps / 2,
                "{changes} of {steps}"
            );
        }
        assert_eq!(ring_steps(1.5), 1169);
    }

    #[test]
    fn the_next_change_is_the_next_step() {
        for scale in [1.0, 1.5, 2.0] {
            for ms in [0, 1, 999, 14_321, 30_000, 59_990, 59_999] {
                let wait = ring_next_change(ms, scale);
                assert!(wait >= Duration::from_millis(1));
                let then = ms + wait.as_millis() as i64;
                assert_ne!(
                    ring_drawn(ms, scale),
                    ring_drawn(then, scale),
                    "{ms} + {wait:?} at {scale}"
                );
                // One millisecond earlier it is the same arc (unless a step is under a millisecond).
                if wait > Duration::from_millis(1) {
                    assert_eq!(ring_drawn(ms, scale), ring_drawn(then - 1, scale));
                }
            }
        }
    }
}
