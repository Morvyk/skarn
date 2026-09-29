//! The control centre's weather card (03 §6.8.3): the current conditions over a bundled vector
//! background, and the next 24 hours as chips.
//!
//! The helper sends the forecast as it fetched it (Open-Meteo's WMO weather codes, HLP.8); what a
//! code means is Skarn's ([`Condition::of`]): one of eight conditions, which with the hour's day
//! flag picks one of the ten backgrounds in `data/weather/`. The backgrounds are vector only
//! (resvg is built without text or raster support, KR §1.4), compiled in with `include_bytes!`
//! and registered in the image store when the control centre opens ([`register`]), where the
//! raster thread draws them at the card's exact pixel size, cover-fitted.

use skarn_panel_proto::panel::{Current, Hour, Weather, WeatherState};
use smithay::input::pointer::CursorIcon;

use super::{clock_card::line, Draw, Part};
use crate::{
    decor::Rgba,
    panel::{strings, theme::PanelText},
    ui::kit::{
        image::{ImageSource, ImageStore},
        inset, rect, widget_id, Align, Fit, Font, ImageKey, ImageStyle, Rect, WidgetId,
    },
};

/// The card's size (03 §6.8.1).
pub const CARD_H: i32 = 240;
/// A chip of the hourly row, and the gap between them.
pub const CHIP_W: i32 = 52;
pub const CHIP_H: i32 = 84;
pub const CHIP_GAP: i32 = 6;
/// The room round the card's contents.
const PAD: i32 = 12;
/// The hours the row shows at most.
pub const HOURS: usize = 24;
/// The scrim under the texts, over the picture: black at 35 %.
const SCRIM: Rgba = Rgba::rgba(0, 0, 0, 89);
/// A chip's fill over the scrim.
const CHIP: Rgba = Rgba::rgba(255, 255, 255, 26);
/// How far a wheel notch scrolls the row, in logical pixels.
pub const NOTCH: i32 = 58;

/// The card's parts.
pub const CARD: WidgetId = widget_id("control-centre/weather");
pub const TEMPERATURE: WidgetId = widget_id("control-centre/weather/temperature");
pub const CONDITION: WidgetId = widget_id("control-centre/weather/condition");
pub const PLACE: WidgetId = widget_id("control-centre/weather/place");
const DETAIL: WidgetId = widget_id("control-centre/weather/detail");
const STALE: WidgetId = widget_id("control-centre/weather/stale");
const STATUS: WidgetId = widget_id("control-centre/weather/status");
const ROW: WidgetId = widget_id("control-centre/weather/hours");
/// The widget of hour `n`'s chip.
pub fn chip_id(n: usize) -> WidgetId {
    crate::ui::kit::widgets::tabs::tab_id(ROW, n)
}

// ---- conditions ---------------------------------------------------------------------------

/// What the weather is, by WMO code group (Q `services/Weather.qml:108-137`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Condition {
    Clear,
    PartlyCloudy,
    Cloudy,
    Fog,
    Drizzle,
    Rain,
    Snow,
    Thunderstorm,
}

impl Condition {
    /// The condition of WMO `code`: 0 clear; 1 and 2 partly cloudy; 3 cloudy; 45 and 48 fog; 51
    /// to 57 drizzle; 61 to 67 and 80 to 82 rain; 71 to 77, 85 and 86 snow; 95 to 99 thunderstorm.
    /// A code the table does not list is cloudy.
    pub fn of(code: u8) -> Condition {
        match code {
            0 => Condition::Clear,
            1 | 2 => Condition::PartlyCloudy,
            3 => Condition::Cloudy,
            45 | 48 => Condition::Fog,
            51..=57 => Condition::Drizzle,
            61..=67 | 80..=82 => Condition::Rain,
            71..=77 | 85 | 86 => Condition::Snow,
            95..=99 => Condition::Thunderstorm,
            _ => Condition::Cloudy,
        }
    }

    /// The name of the bundled background (`weather/rain`; the file is `data/weather/rain.svg`).
    pub fn background(self, day: bool) -> &'static str {
        match (self, day) {
            (Condition::Clear, true) => "weather/clear-day",
            (Condition::Clear, false) => "weather/clear-night",
            (Condition::PartlyCloudy, true) => "weather/partly-cloudy-day",
            (Condition::PartlyCloudy, false) => "weather/partly-cloudy-night",
            (Condition::Cloudy, _) => "weather/cloudy",
            (Condition::Fog, _) => "weather/fog",
            (Condition::Drizzle, _) => "weather/drizzle",
            (Condition::Rain, _) => "weather/rain",
            (Condition::Snow, _) => "weather/snow",
            (Condition::Thunderstorm, _) => "weather/thunderstorm",
        }
    }

    /// The Nerd Font glyph of a chip (`nf-md-weather_*`).
    pub fn glyph(self, day: bool) -> &'static str {
        match (self, day) {
            (Condition::Clear, true) => "\u{f0599}",
            (Condition::Clear, false) => "\u{f0594}",
            (Condition::PartlyCloudy, true) => "\u{f0595}",
            (Condition::PartlyCloudy, false) => "\u{f0f31}",
            (Condition::Cloudy, _) => "\u{f0590}",
            (Condition::Fog, _) => "\u{f0591}",
            (Condition::Drizzle, _) => "\u{f0597}",
            (Condition::Rain, _) => "\u{f0596}",
            (Condition::Snow, _) => "\u{f0598}",
            (Condition::Thunderstorm, _) => "\u{f0593}",
        }
    }
}

/// The ten backgrounds, compiled in: the store's name and the file's bytes.
const SVGS: [(&str, &[u8]); 10] = [
    (
        "weather/clear-day",
        include_bytes!("../../../data/weather/clear-day.svg"),
    ),
    (
        "weather/clear-night",
        include_bytes!("../../../data/weather/clear-night.svg"),
    ),
    (
        "weather/partly-cloudy-day",
        include_bytes!("../../../data/weather/partly-cloudy-day.svg"),
    ),
    (
        "weather/partly-cloudy-night",
        include_bytes!("../../../data/weather/partly-cloudy-night.svg"),
    ),
    ("weather/cloudy", include_bytes!("../../../data/weather/cloudy.svg")),
    ("weather/fog", include_bytes!("../../../data/weather/fog.svg")),
    ("weather/drizzle", include_bytes!("../../../data/weather/drizzle.svg")),
    ("weather/rain", include_bytes!("../../../data/weather/rain.svg")),
    ("weather/snow", include_bytes!("../../../data/weather/snow.svg")),
    (
        "weather/thunderstorm",
        include_bytes!("../../../data/weather/thunderstorm.svg"),
    ),
];

/// Puts the backgrounds in `store` (again is harmless: a name is its key).
pub fn register(store: &mut ImageStore) {
    for (name, bytes) in SVGS {
        store.register(ImageKey::bundled(name), ImageSource::BundledSvg { name, bytes });
    }
}

/// The names of the bundled backgrounds, for the tests and the preview.
#[cfg_attr(not(test), allow(dead_code))]
pub fn background_names() -> impl Iterator<Item = &'static str> {
    SVGS.iter().map(|(name, _)| *name)
}

// ---- what the card shows ------------------------------------------------------------------

/// A temperature as the card shows it: whole degrees, "14°" (the units are the config's, the
/// helper's numbers already in them).
pub fn degrees(value: f32) -> String {
    if value.is_finite() {
        format!("{}°", value.round() as i32)
    } else {
        "–".to_owned()
    }
}

/// What the card is in.
#[derive(Clone, Debug, PartialEq)]
pub enum State<'a> {
    Loading,
    NoPlace,
    Unavailable,
    Ok { weather: &'a Weather, current: &'a Current },
}

/// The state of `weather`: the helper's, and whether it holds anything to show.
pub fn state(weather: Option<&Weather>) -> State<'_> {
    let Some(weather) = weather else {
        return State::Loading;
    };
    match (weather.state, weather.current.as_ref()) {
        (WeatherState::NoPlace, _) => State::NoPlace,
        (WeatherState::Loading, None) => State::Loading,
        (_, None) => State::Unavailable,
        (_, Some(current)) => State::Ok { weather, current },
    }
}

/// `unix_s` as a local `HH:MM` at `utc_offset_s` east of UTC.
pub fn local_hhmm(unix_s: i64, utc_offset_s: i32) -> String {
    chrono::DateTime::from_timestamp(unix_s.saturating_add(i64::from(utc_offset_s)), 0)
        .map(|time| time.naive_utc().format("%H:%M").to_string())
        .unwrap_or_default()
}

/// The hours the row shows: at most [`HOURS`].
pub fn hours(weather: &Weather) -> &[Hour] {
    &weather.hourly[..weather.hourly.len().min(HOURS)]
}

/// How wide the row's content is.
pub fn row_width(count: usize) -> i32 {
    let count = count as i32;
    if count == 0 {
        0
    } else {
        count * CHIP_W + (count - 1) * CHIP_GAP
    }
}

/// The largest scroll offset of the row in a viewport `view` wide.
pub fn max_offset(count: usize, view: i32) -> i32 {
    (row_width(count) - view).max(0)
}

/// The row's rectangle in the card `r`.
pub fn row_rect(r: Rect) -> Rect {
    rect(
        r.loc.x + PAD,
        r.loc.y + r.size.h - PAD - CHIP_H,
        r.size.w - 2 * PAD,
        CHIP_H,
    )
}

/// The card `r` (see the module documentation): `offset` is the row's scroll.
pub(super) fn draw(d: &mut Draw<'_, '_, '_>, r: Rect, weather: Option<&Weather>, offset: i32) {
    let theme = d.cx.theme;
    let radius = d.ctx.theme.radius as f32;
    let radii = [radius; 4];
    let state = state(weather);

    // The background: the picture of the conditions under a scrim, always the same elements
    // (nothing drawn of a picture when there is none).
    let (name, shown) = match &state {
        State::Ok { current, .. } => (Condition::of(current.code).background(current.is_day), true),
        _ => ("weather/cloudy", false),
    };
    d.frame.image(
        (CARD, 0),
        r,
        ImageKey::bundled(name),
        ImageStyle {
            fit: Fit::Cover,
            radii,
            opacity: if shown { 255 } else { 0 },
            placeholder: shown.then_some(theme.card),
            ..ImageStyle::default()
        },
    );
    d.frame
        .fill((CARD, 1), r, if shown { SCRIM } else { theme.card }, radii);

    let body = theme.font(PanelText::Body);
    let strong = theme.font(PanelText::Strong);
    let caption = theme.font(PanelText::Caption);
    let title = theme.font(PanelText::Title);
    let big = Font {
        bold: true,
        ..theme.font(PanelText::Display(56))
    };
    let status = match &state {
        State::Loading => Some(strings::WEATHER_LOADING),
        State::NoPlace => Some(strings::WEATHER_NO_PLACE),
        State::Unavailable => Some(strings::WEATHER_UNAVAILABLE),
        State::Ok { .. } => None,
    };
    // The status of a card with nothing to show, in the middle.
    d.frame.text(
        (STATUS, 0),
        inset(r, PAD),
        status.unwrap_or_default(),
        title,
        theme.subtext,
        Align::Centre,
    );

    // The top row.
    let (mut temperature, mut condition, mut detail, mut place, mut stale) =
        (String::new(), "", String::new(), "", String::new());
    if let State::Ok { weather, current } = &state {
        temperature = degrees(current.temperature);
        condition = strings::weather_condition(Condition::of(current.code));
        detail = strings::weather_detail(
            weather.today_max.map(degrees),
            weather.today_min.map(degrees),
            current.humidity_percent,
        );
        place = weather.place.as_str();
        if weather.stale {
            stale = strings::weather_updated(
                &weather
                    .fetched_unix_s
                    .map_or(String::new(), |at| local_hhmm(at, d.cx.now.utc_offset_s)),
            );
        }
    }
    let x = r.loc.x + PAD + 4;
    let y = r.loc.y + PAD;
    let big_w = d.measure.width(&temperature, big).max(1);
    let big_h = line(big);
    d.frame.text(
        (TEMPERATURE, 0),
        rect(x, y, big_w, big_h),
        &temperature,
        big,
        Rgba::rgb(255, 255, 255),
        Align::Start,
    );
    let text_x = x + big_w + 14;
    let place_w = d.measure.width(place, strong).min(r.size.w / 3);
    let text_w = (r.loc.x + r.size.w - PAD - place_w - 12 - text_x).max(0);
    d.frame.text(
        (CONDITION, 0),
        rect(text_x, y + 10, text_w, line(title)),
        condition,
        title,
        Rgba::rgb(255, 255, 255),
        Align::Start,
    );
    d.frame.text(
        (DETAIL, 0),
        rect(text_x, y + 10 + line(title) + 2, text_w, line(body)),
        &detail,
        body,
        Rgba::rgb(235, 238, 242),
        Align::Start,
    );
    d.frame.text(
        (PLACE, 0),
        rect(
            r.loc.x + r.size.w - PAD - place_w - 4,
            y + 10,
            place_w + 4,
            line(strong),
        ),
        place,
        strong,
        Rgba::rgb(255, 255, 255),
        Align::End,
    );
    d.frame.text(
        (STALE, 0),
        rect(
            r.loc.x + PAD + r.size.w / 2,
            y + 10 + line(strong) + 2,
            r.size.w / 2 - 2 * PAD - 4,
            line(caption),
        ),
        &stale,
        caption,
        theme.neutral,
        Align::End,
    );

    // The hours, sideways.
    let viewport = row_rect(r);
    let hours = match &state {
        State::Ok { weather, .. } => hours(weather),
        _ => &[],
    };
    let offset = offset.clamp(0, max_offset(hours.len(), viewport.size.w));
    d.frame.clipped(ROW, viewport, |frame| {
        for (n, hour) in hours.iter().enumerate() {
            let at = rect(
                viewport.loc.x + n as i32 * (CHIP_W + CHIP_GAP) - offset,
                viewport.loc.y,
                CHIP_W,
                CHIP_H,
            );
            if at.loc.x + at.size.w <= viewport.loc.x || at.loc.x >= viewport.loc.x + viewport.size.w {
                continue;
            }
            let id = chip_id(n);
            frame.fill((id, 0), at, CHIP, [radius; 4]);
            let time = local_hhmm(hour.unix_s, d.cx.now.utc_offset_s);
            frame.text(
                (id, 1),
                rect(at.loc.x, at.loc.y + 6, at.size.w, line(caption)),
                &time,
                caption,
                Rgba::rgb(235, 238, 242),
                Align::Centre,
            );
            let glyph = Font {
                size: (theme.font_size * 20.0 / 13.0).round(),
                ..theme.font(PanelText::Glyph)
            };
            frame.text(
                (id, 2),
                rect(at.loc.x, at.loc.y + 6 + line(caption) + 8, at.size.w, line(glyph)),
                Condition::of(hour.code).glyph(hour.is_day),
                glyph,
                Rgba::rgb(255, 255, 255),
                Align::Centre,
            );
            frame.text(
                (id, 3),
                rect(
                    at.loc.x,
                    at.loc.y + at.size.h - 6 - line(strong),
                    at.size.w,
                    line(strong),
                ),
                &degrees(hour.temperature),
                strong,
                Rgba::rgb(255, 255, 255),
                Align::Centre,
            );
        }
    });
    // The wheel scrolls it sideways; the row is one hit.
    if !hours.is_empty() {
        d.frame.hit(ROW, viewport, CursorIcon::Default);
        d.parts.insert(
            ROW,
            Part::Hours {
                count: hours.len(),
                view: viewport.size.w,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wmo_mapping_table() {
        let expected = [
            (0, Condition::Clear),
            (1, Condition::PartlyCloudy),
            (2, Condition::PartlyCloudy),
            (3, Condition::Cloudy),
            (45, Condition::Fog),
            (48, Condition::Fog),
            (51, Condition::Drizzle),
            (53, Condition::Drizzle),
            (55, Condition::Drizzle),
            (56, Condition::Drizzle),
            (57, Condition::Drizzle),
            (61, Condition::Rain),
            (63, Condition::Rain),
            (65, Condition::Rain),
            (66, Condition::Rain),
            (67, Condition::Rain),
            (80, Condition::Rain),
            (81, Condition::Rain),
            (82, Condition::Rain),
            (71, Condition::Snow),
            (73, Condition::Snow),
            (75, Condition::Snow),
            (77, Condition::Snow),
            (85, Condition::Snow),
            (86, Condition::Snow),
            (95, Condition::Thunderstorm),
            (96, Condition::Thunderstorm),
            (99, Condition::Thunderstorm),
            // Not in the table: cloudy.
            (4, Condition::Cloudy),
            (44, Condition::Cloudy),
            (60, Condition::Cloudy),
            (100, Condition::Cloudy),
        ];
        for (code, condition) in expected {
            assert_eq!(Condition::of(code), condition, "WMO {code}");
        }
    }

    #[test]
    fn every_condition_has_a_bundled_background_by_day_and_night() {
        let names: Vec<&str> = background_names().collect();
        assert_eq!(names.len(), 10);
        for code in 0..=99u8 {
            for day in [true, false] {
                let name = Condition::of(code).background(day);
                assert!(names.contains(&name), "{name} is bundled");
            }
        }
        // The two conditions with a night sky have their own.
        assert_ne!(Condition::Clear.background(true), Condition::Clear.background(false));
        assert_ne!(
            Condition::PartlyCloudy.background(true),
            Condition::PartlyCloudy.background(false)
        );
        assert_eq!(Condition::Rain.background(true), Condition::Rain.background(false));
    }

    #[test]
    fn the_bundled_backgrounds_are_vector_pictures() {
        for (name, bytes) in SVGS {
            let text = std::str::from_utf8(bytes).unwrap_or_else(|_| panic!("{name} is text"));
            assert!(
                text.contains("<svg") && text.contains("viewBox=\"0 0 536 240\""),
                "{name}"
            );
            // resvg is built without text or raster support: nothing may need either.
            assert!(!text.contains("<text") && !text.contains("<image"), "{name}");
        }
    }

    #[test]
    fn temperatures_and_hours_read_as_the_card_shows_them() {
        assert_eq!(degrees(14.2), "14°");
        assert_eq!(degrees(-0.4), "0°");
        assert_eq!(degrees(-2.5), "-3°");
        assert_eq!(degrees(f32::NAN), "–");
        // 2026-09-27 15:00 UTC, and two hours east.
        assert_eq!(local_hhmm(1_790_521_200, 0), "15:00");
        assert_eq!(local_hhmm(1_790_521_200, 7200), "17:00");
        assert_eq!(row_width(0), 0);
        assert_eq!(row_width(24), 24 * 52 + 23 * 6);
        assert_eq!(max_offset(24, 512), 24 * 52 + 23 * 6 - 512);
        assert_eq!(max_offset(3, 512), 0);
    }
}
