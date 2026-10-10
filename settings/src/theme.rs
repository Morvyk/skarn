//! The settings window follows the selected file's decorations. Colours use the
//! chooser's straight sRGB/alpha-over-background convention and safe fallbacks.

use iced::{theme::Palette, Color, Theme};
use skarn_settings::document::{key_path, Document};

pub fn font(doc: &Document) -> iced::Font {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, OnceLock};
    let name = doc
        .value(&key_path(&["decorations", "font"]))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return iced::Font::DEFAULT;
    }
    // iced names are static. Intern once per family, with a bound for a long-lived
    // settings session in which the user repeatedly edits an arbitrary font name.
    static NAMES: OnceLock<Mutex<BTreeMap<String, &'static str>>> = OnceLock::new();
    let mut names = NAMES.get_or_init(Default::default).lock().unwrap();
    if let Some(name) = names.get(name) {
        return iced::Font::with_name(name);
    }
    if names.len() >= 256 {
        return iced::Font::DEFAULT;
    }
    let family = Box::leak(name.to_owned().into_boxed_str());
    names.insert(name.to_owned(), family);
    iced::Font::with_name(family)
}

pub fn text_size(doc: &Document) -> f32 {
    let value = doc.value(&key_path(&["decorations", "font_size"]));
    value
        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|v| v as f64)))
        .filter(|n| n.is_finite())
        .unwrap_or(13.0)
        .clamp(10.0, 24.0) as f32
        + 1.0
}

/// Resolve only on a worker. Missing icons leave the readable page label intact.
pub fn icons(theme: String) -> Vec<Option<iced::widget::svg::Handle>> {
    let theme = if theme.trim().is_empty() {
        "hicolor"
    } else {
        &theme
    };
    [
        "preferences-system",
        "input-keyboard",
        "video-display",
        "preferences-desktop-keyboard-shortcuts",
        "preferences-desktop-theme",
        "preferences-desktop-effects",
        "preferences-desktop-virtual",
        "preferences-system-windows",
        "system-lock-screen",
        "camera-photo",
        "security-high",
        "preferences-desktop",
        "text-x-generic",
    ]
    .into_iter()
    .map(|name| {
        freedesktop_icons::lookup(name)
            .with_size(24)
            .with_theme(theme)
            .with_cache()
            .force_svg()
            .find()
            .filter(|p| p.extension().is_some_and(|x| x == "svg"))
            .map(iced::widget::svg::Handle::from_path)
    })
    .collect()
}

pub fn rgba(hex: &str) -> Option<Color> {
    let hex = hex.trim().trim_start_matches('#');
    let expanded = match hex.len() {
        3 | 4 => hex.chars().flat_map(|ch| [ch, ch]).collect::<String>(),
        6 | 8 => hex.to_owned(),
        _ => return None,
    };
    let mut bytes = vec![];
    for part in expanded.as_bytes().as_chunks::<2>().0 {
        bytes.push(u8::from_str_radix(std::str::from_utf8(part).ok()?, 16).ok()?);
    }
    Some(Color::from_rgba8(
        bytes[0],
        bytes[1],
        bytes[2],
        bytes.get(3).copied().unwrap_or(255) as f32 / 255.0,
    ))
}

fn over(foreground: Color, background: Color) -> Color {
    let a = foreground.a;
    Color {
        r: foreground.r * a + background.r * (1.0 - a),
        g: foreground.g * a + background.g * (1.0 - a),
        b: foreground.b * a + background.b * (1.0 - a),
        a: 1.0,
    }
}

pub fn from_document(doc: &Document) -> Theme {
    let color = |name: &str, default: &str| {
        doc.value(&key_path(&["decorations", name]))
            .and_then(|v| v.as_str())
            .and_then(rgba)
            .unwrap_or_else(|| rgba(default).expect("valid built-in colour"))
    };
    let mut background = color("inactive_background", "#202326");
    background.a = 1.0;
    Theme::custom(
        "Skarn",
        Palette {
            background,
            text: over(color("active_text", "#fcfcfc"), background),
            primary: over(color("active_border", "#3daee9"), background),
            success: Color::from_rgb8(39, 174, 96),
            warning: Color::from_rgb8(246, 179, 61),
            danger: over(color("close_hover", "#da4453"), background),
        },
    )
}
