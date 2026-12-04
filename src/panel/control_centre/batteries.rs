//! The control centre's batteries: one row for every device that has one, under the media and
//! monitor cards, as wide as the popup. The helper lists them from UPower (the machine's own
//! battery first, then a UPS, then the others by name): a laptop's battery, wireless mice and
//! keyboards, headsets, game controllers, a phone.
//!
//! ```text
//! +------------------------------------------------------------------+
//! | [m]  Logitech G309                               ###-------  25% |
//! | [k]  Keychron K2                               ^ ########--  90% |
//! +------------------------------------------------------------------+
//! ```
//!
//! A row is the device's icon (by what it is), its name, a bar and the percentage. The bar is
//! the accent, `neutral` at [`LOW`] and below and `negative` at [`CRITICAL`] and below; a battery
//! being charged has a bolt before its bar and keeps the accent however low it is, since it is
//! on its way up. A device that gives no name is called by what it is ("Battery", "Mouse"), with
//! a number when there are several ([`names`]).
//!
//! With no device there is no card: the popup is as it was, [`height`] 0.

use skarn_panel_proto::panel::{Battery, BatteryKind};

use super::{clock_card::line, Draw};
use crate::{
    decor::Rgba,
    panel::{
        strings,
        theme::{PanelText, PanelTheme},
    },
    ui::kit::{rect, widget_id, widgets::tabs::tab_id, Align, Rect, WidgetId},
};

/// The room round the rows, and a row's height.
const PAD: i32 = 10;
pub const ROW: i32 = 32;
/// The icon's box, the gaps between a row's parts, the bar and the percentage's box.
const ICON: i32 = 24;
const GAP: i32 = 10;
const BAR_W: i32 = 120;
const BAR_H: i32 = 6;
const PERCENT: i32 = 40;
/// The bolt of a battery being charged, and its glyph (`nf-md-lightning_bolt`).
const BOLT: i32 = 16;
const BOLT_GLYPH: &str = "\u{f140b}";

/// At and below these percentages the bar turns `neutral` and `negative`.
pub const LOW: u8 = 20;
pub const CRITICAL: u8 = 10;

/// The card's fill, and the rows ([`row_id`]).
pub const CARD: WidgetId = widget_id("control-centre/batteries");
const ROWS: WidgetId = widget_id("control-centre/batteries/row");

/// The widget of row `n`.
pub fn row_id(n: usize) -> WidgetId {
    tab_id(ROWS, n)
}

/// The card's height with `count` devices; 0 without any, where there is no card.
pub fn height(count: usize) -> i32 {
    match count {
        0 => 0,
        count => 2 * PAD + count as i32 * ROW,
    }
}

/// The icon of a device of `kind` (Material Design Icons, as the Bluetooth list's).
pub fn glyph(kind: BatteryKind) -> &'static str {
    match kind {
        // nf-md-battery, nf-md-power_plug
        BatteryKind::System => "\u{f0079}",
        BatteryKind::Ups => "\u{f06a5}",
        BatteryKind::Mouse => "\u{f037d}",
        BatteryKind::Keyboard => "\u{f030c}",
        // nf-md-trackpad, nf-md-pen
        BatteryKind::Touchpad => "\u{f07f8}",
        BatteryKind::Pen => "\u{f03ea}",
        BatteryKind::Controller => "\u{f0297}",
        BatteryKind::Headset => "\u{f02ce}",
        BatteryKind::Speaker => "\u{f04c3}",
        BatteryKind::Phone => "\u{f011c}",
        BatteryKind::Tablet => "\u{f04f6}",
        BatteryKind::Computer => "\u{f0322}",
        // nf-md-battery_outline
        BatteryKind::Other => "\u{f008e}",
    }
}

/// The colour of a battery's bar and percentage.
pub fn level_colour(theme: &PanelTheme, battery: &Battery) -> Rgba {
    if battery.charging {
        theme.accent
    } else if battery.percent <= CRITICAL {
        theme.negative
    } else if battery.percent <= LOW {
        theme.neutral
    } else {
        theme.accent
    }
}

/// What each row calls its device: the device's own name, or what it is when it gives none,
/// numbered when several of one kind give none ("Battery 1", "Battery 2").
pub fn names(batteries: &[Battery]) -> Vec<String> {
    let unnamed = |kind: BatteryKind| {
        batteries
            .iter()
            .filter(move |battery| battery.name.is_empty() && battery.kind == kind)
    };
    let mut seen: Vec<(BatteryKind, usize)> = Vec::new();
    batteries
        .iter()
        .map(|battery| {
            if !battery.name.is_empty() {
                return battery.name.clone();
            }
            let kind = strings::battery_kind(battery.kind);
            if unnamed(battery.kind).count() < 2 {
                return kind.to_owned();
            }
            let nth = match seen.iter_mut().find(|(seen, _)| *seen == battery.kind) {
                Some((_, nth)) => {
                    *nth += 1;
                    *nth
                }
                None => {
                    seen.push((battery.kind, 1));
                    1
                }
            };
            strings::battery_numbered(kind, nth)
        })
        .collect()
}

/// How much of a `width` wide bar is filled at `percent`: whole pixels, and at least one end's
/// worth while anything is left, so that 1 % is not an empty bar.
pub fn filled(width: i32, percent: u8) -> i32 {
    let exact = (width * i32::from(percent.min(100)) + 50) / 100;
    if percent == 0 {
        0
    } else {
        exact.clamp(BAR_H.min(width), width)
    }
}

/// Draws the card into `r` ([`height`] tall): nothing without a device.
pub(super) fn draw(d: &mut Draw<'_, '_, '_>, r: Rect, batteries: &[Battery]) {
    if batteries.is_empty() {
        return;
    }
    let theme = d.cx.theme;
    let radius = d.ctx.theme.radius as f32;
    d.frame.fill((CARD, 0), r, theme.card, [radius; 4]);
    let body = theme.font(PanelText::Body);
    let strong = theme.font(PanelText::Strong);
    let icon = theme.font(PanelText::Glyph);
    let small = theme.font(PanelText::GlyphSmall);
    let right = r.loc.x + r.size.w - PAD;
    let bar_x = right - PERCENT - GAP - BAR_W;
    let name_x = r.loc.x + PAD + ICON + GAP;
    for (n, (battery, name)) in batteries.iter().zip(names(batteries)).enumerate() {
        let id = row_id(n);
        let y = r.loc.y + PAD + n as i32 * ROW;
        let centred = |height: i32| y + (ROW - height) / 2;
        d.frame.text(
            (id, 1),
            rect(r.loc.x + PAD, centred(line(icon)), ICON, line(icon)),
            glyph(battery.kind),
            icon,
            theme.subtext,
            Align::Centre,
        );
        let bolt = if battery.charging { BOLT + GAP / 2 } else { 0 };
        d.frame.text(
            (id, 2),
            rect(name_x, centred(line(body)), bar_x - GAP - bolt - name_x, line(body)),
            &name,
            body,
            theme.text,
            Align::Start,
        );
        if battery.charging {
            d.frame.text(
                (id, 3),
                rect(bar_x - GAP / 2 - BOLT, centred(line(small)), BOLT, line(small)),
                BOLT_GLYPH,
                small,
                theme.accent,
                Align::Centre,
            );
        }
        let colour = level_colour(theme, battery);
        let bar = rect(bar_x, centred(BAR_H), BAR_W, BAR_H);
        let round = BAR_H as f32 / 2.0;
        d.frame.fill((id, 4), bar, theme.divider, [round; 4]);
        d.frame.fill(
            (id, 5),
            rect(bar.loc.x, bar.loc.y, filled(BAR_W, battery.percent), BAR_H),
            colour,
            [round; 4],
        );
        d.frame.text(
            (id, 6),
            rect(right - PERCENT, centred(line(strong)), PERCENT, line(strong)),
            &strings::battery_percent(battery.percent),
            strong,
            if colour == theme.accent { theme.text } else { colour },
            Align::End,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn battery(name: &str, kind: BatteryKind, percent: u8, charging: bool) -> Battery {
        Battery {
            name: name.to_owned(),
            kind,
            percent,
            charging,
        }
    }

    #[test]
    fn the_card_is_as_tall_as_its_rows_and_absent_without_any() {
        assert_eq!(height(0), 0);
        assert_eq!(height(1), 2 * PAD + ROW);
        assert_eq!(height(4), 2 * PAD + 4 * ROW);
    }

    #[test]
    fn a_device_without_a_name_is_called_by_what_it_is() {
        let list = [
            battery("", BatteryKind::System, 80, false),
            battery("Logitech G309", BatteryKind::Mouse, 25, false),
            battery("", BatteryKind::Keyboard, 60, false),
        ];
        assert_eq!(names(&list), ["Battery", "Logitech G309", "Keyboard"]);
        // Two batteries of the machine's own, and a named mouse beside an unnamed one.
        let list = [
            battery("", BatteryKind::System, 80, false),
            battery("", BatteryKind::System, 40, false),
            battery("MX Master", BatteryKind::Mouse, 25, false),
            battery("", BatteryKind::Mouse, 60, false),
        ];
        assert_eq!(names(&list), ["Battery 1", "Battery 2", "MX Master", "Mouse"]);
        assert_eq!(names(&[]), Vec::<String>::new());
        // Every kind has a word.
        for kind in [
            BatteryKind::System,
            BatteryKind::Ups,
            BatteryKind::Mouse,
            BatteryKind::Keyboard,
            BatteryKind::Touchpad,
            BatteryKind::Pen,
            BatteryKind::Controller,
            BatteryKind::Headset,
            BatteryKind::Speaker,
            BatteryKind::Phone,
            BatteryKind::Tablet,
            BatteryKind::Computer,
            BatteryKind::Other,
        ] {
            assert!(!strings::battery_kind(kind).is_empty());
            assert!(!glyph(kind).is_empty());
        }
    }

    #[test]
    fn the_bar_turns_at_twenty_and_ten_and_stays_the_accent_while_charging() {
        let theme = PanelTheme::default();
        let colour = |percent, charging| level_colour(&theme, &battery("", BatteryKind::Mouse, percent, charging));
        assert_eq!(colour(100, false), theme.accent);
        assert_eq!(colour(21, false), theme.accent);
        assert_eq!(colour(20, false), theme.neutral);
        assert_eq!(colour(11, false), theme.neutral);
        assert_eq!(colour(10, false), theme.negative);
        assert_eq!(colour(0, false), theme.negative);
        assert_eq!(colour(5, true), theme.accent);
        assert_eq!(colour(15, true), theme.accent);
    }

    #[test]
    fn the_bar_fills_in_whole_pixels_and_never_looks_empty_with_charge_left() {
        assert_eq!(filled(BAR_W, 0), 0);
        assert_eq!(filled(BAR_W, 100), BAR_W);
        assert_eq!(filled(BAR_W, 50), BAR_W / 2);
        assert_eq!(filled(BAR_W, 25), 30);
        // 1 % of 120 is a pixel: one round end is shown instead.
        assert_eq!(filled(BAR_W, 1), BAR_H);
        assert_eq!(filled(BAR_W, 200), BAR_W);
        // It only ever grows with the percentage.
        let mut last = 0;
        for percent in 0..=100 {
            let now = filled(BAR_W, percent);
            assert!(now >= last && now <= BAR_W, "{percent}");
            last = now;
        }
    }
}
