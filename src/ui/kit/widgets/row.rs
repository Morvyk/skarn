//! The bar's buttons, list rows and count badges (02 §12.4).
//!
//! A panel button is the whole height of the bar for the pointer (the screen's edge counts, 03
//! §1.5) with a 32 px highlight centred in it, which goes from transparent to `card_hover` on
//! hover, `0x30` stronger while pressed and `card_active` while the button's popup is open. The
//! colour moves over 120 ms: the owner tweens a *level* (0 idle, 1 hover, 2 pressed, 3 open,
//! [`panel_button_level`]) with the widget's animation state and the highlight is the colour
//! between the two levels it is between, so a hover that comes and goes fades instead of
//! blinking and the element stays the same one throughout.
//!
//! A list row is a 30 to 64 px line of a menu, the notification history, the mixer or the
//! clipboard manager: an icon, a title with an optional subtitle under it, optional text at its
//! end, with hover and selection.

// The bar and the popups draw them (CMP.*).
#![allow(dead_code)]

use std::time::Duration;

use smithay::input::pointer::CursorIcon;

use super::{hover, radii, rings, Ctx, OFF, PART_BODY, PART_HOVER, PART_OWN};
use crate::{
    decor::{IconSource, Rgba},
    ui::kit::{
        faded, on_colour, rect,
        time::{AnimState, Motion},
        Align, Fit, Font, Frame, HitOpts, ImageKey, ImageStyle, Rect, TextStyle, Theme, WidgetId, LINE_HEIGHT_SCALE,
    },
};

/// The visible highlight of a bar button (03 §1.5).
pub const PANEL_HIGHLIGHT: i32 = 32;
/// The room between a bar button's edge and its content (03 §6.1: `12 + glyph + 4 + caption +
/// 12`).
pub const PANEL_PADDING: i32 = 12;
/// The gap between a bar button's glyph and its caption.
pub const PANEL_GLYPH_GAP: i32 = 4;

/// The highlight levels of a bar button, which its colour is tweened between.
pub const LEVEL_IDLE: f32 = 0.0;
pub const LEVEL_HOVER: f32 = 1.0;
pub const LEVEL_PRESSED: f32 = 2.0;
pub const LEVEL_OPEN: f32 = 3.0;

/// One line of text in a button or a row: its font, and a colour other than the one the widget
/// would choose (a critical count in `negative`, a muted glyph in `subtext`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Label<'a> {
    pub text: &'a str,
    pub font: Font,
    pub color: Option<Rgba>,
}

impl<'a> Label<'a> {
    /// `text` in `font`, in the widget's colour.
    pub fn new(text: &'a str, font: Font) -> Label<'a> {
        Label {
            text,
            font,
            color: None,
        }
    }

    /// The label in `color`.
    pub fn color(self, color: Rgba) -> Label<'a> {
        Label {
            color: Some(color),
            ..self
        }
    }
}

/// What a bar button shows (03 §6.1): Nerd glyphs and captions come with their fonts (the panel
/// theme's `Glyph` and `Caption`), since the kit's theme has only the dialogs' type scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ButtonContent<'a> {
    /// A glyph, centred (the launcher, the control centre).
    Glyph(Label<'a>),
    /// A glyph then a caption, from the button's padding (the bell and its count, the volume).
    GlyphCaption { glyph: Label<'a>, caption: Label<'a> },
    /// A theme or window icon `size` px square, centred (a task).
    Icon { source: &'a IconSource, size: i32 },
    /// A picture of the image store `size` px square, centred (a tray item's pixmap).
    Image { image: ImageKey, size: i32 },
    /// Text, centred (the clock).
    Text(Label<'a>),
    /// Lines of text one under the other, each centred, the block centred in the button: the
    /// clock in a bar that is a column. At most [`STACK_LINES`] are drawn.
    Stack(&'a [Label<'a>]),
}

/// The most lines a [`ButtonContent::Stack`] draws.
pub const STACK_LINES: usize = 6;

/// How tall a [`ButtonContent::Stack`] of `fonts` is: its lines, one under the other.
pub fn stack_height(fonts: impl IntoIterator<Item = Font>) -> i32 {
    fonts.into_iter().take(STACK_LINES).map(line).sum()
}

/// How a bar button is drawn and acts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelButton {
    /// Its popup is open: `card_active`.
    pub open: bool,
    /// False: drawn at 40 % opacity and inert (a stale tray item).
    pub enabled: bool,
    /// The highlight's level, the owner's tween ([`panel_button_anim`]); `None` for the level the
    /// widget state asks for, unanimated.
    pub level: Option<f32>,
    /// How hovering it is timed and whether it has a tooltip.
    pub opts: HitOpts,
    /// The highlight's height: [`PANEL_HIGHLIGHT`] (its width in a `vertical` button).
    pub highlight: i32,
    /// The room at either end before the content: [`PANEL_PADDING`].
    pub padding: i32,
    /// The button is in a column (a bar along the left or the right edge of the output): `r` is
    /// as wide as the bar, the highlight [`PanelButton::highlight`] wide centred in it and as
    /// tall as `r`, and a glyph's caption goes under the glyph, not beside it.
    pub vertical: bool,
}

impl Default for PanelButton {
    fn default() -> PanelButton {
        PanelButton {
            open: false,
            enabled: true,
            level: None,
            opts: HitOpts::default(),
            highlight: PANEL_HIGHLIGHT,
            padding: PANEL_PADDING,
            vertical: false,
        }
    }
}

/// The level a bar button's highlight heads for: open, pressed (with the pointer still on it),
/// hovered, or idle; idle while it is disabled.
pub fn panel_button_level(ctx: &Ctx<'_>, id: WidgetId, button: &PanelButton) -> f32 {
    if !button.enabled {
        LEVEL_IDLE
    } else if button.open {
        LEVEL_OPEN
    } else if ctx.pressed(id) {
        LEVEL_PRESSED
    } else if ctx.hovered(id) {
        LEVEL_HOVER
    } else {
        LEVEL_IDLE
    }
}

/// The highlight's level at `now`, moving over 120 ms (03 §1.5): for [`PanelButton::level`].
pub fn panel_button_anim(
    anim: &mut AnimState,
    ctx: &Ctx<'_>,
    id: WidgetId,
    button: &PanelButton,
    now: Duration,
) -> f32 {
    anim.value(
        (id, PART_HOVER),
        panel_button_level(ctx, id, button),
        Motion::BUTTON,
        now,
    )
}

/// `a` and `b` mixed `t` (0: `a`, 1: `b`) as light mixes: premultiplied, so a colour fading from
/// transparent does not pass through black.
fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let alpha = f32::from(a.a) + (f32::from(b.a) - f32::from(a.a)) * t;
    if alpha <= 0.0 {
        return OFF;
    }
    let channel = |ca: u8, cb: u8| {
        let pa = f32::from(ca) * f32::from(a.a);
        let pb = f32::from(cb) * f32::from(b.a);
        ((pa + (pb - pa) * t) / alpha).round().clamp(0.0, 255.0) as u8
    };
    Rgba::rgba(
        channel(a.r, b.r),
        channel(a.g, b.g),
        channel(a.b, b.b),
        alpha.round().clamp(0.0, 255.0) as u8,
    )
}

/// The highlight's colour at `level` (fractional while it moves): between the colours of the two
/// levels around it.
pub fn panel_highlight(theme: &Theme, level: f32) -> Rgba {
    let stops = [OFF, theme.hover, theme.hover_overlay(true), theme.active];
    let level = if level > 0.0 { level.min(LEVEL_OPEN) } else { 0.0 };
    let below = (level.floor() as usize).min(stops.len() - 1);
    let above = (below + 1).min(stops.len() - 1);
    mix(stops[below], stops[above], level - below as f32)
}

/// The height of a line of `font`, as the text renderer draws it.
fn line(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// A rectangle `w` wide and a line of `font` tall at `x`, centred on `middle_y`.
fn text_rect(x: i32, w: i32, middle_y: i32, font: Font) -> Rect {
    let h = line(font);
    rect(x, middle_y - h / 2, w.max(0), h)
}

/// The lines of a button one under the other in `r`, each centred across it and the block
/// centred along it; `colour` gives each label's colour.
fn stack(frame: &mut Frame, id: WidgetId, r: Rect, lines: &[Label<'_>], colour: impl Fn(&Label<'_>) -> Rgba) {
    let lines = &lines[..lines.len().min(STACK_LINES)];
    let total = stack_height(lines.iter().map(|label| label.font));
    let mut y = r.loc.y + (r.size.h - total) / 2;
    for (n, label) in lines.iter().enumerate() {
        let h = line(label.font);
        let at = rect(r.loc.x, y, r.size.w.max(0), h);
        frame.text(
            (id, PART_OWN + n as u8),
            at,
            label.text,
            label.font,
            colour(label),
            Align::Centre,
        );
        y += h;
    }
}

/// A bar button in `r` (the bar's height; its width for a `vertical` one): the hit is all of
/// `r`, the highlight `button.highlight` tall centred in it (wide, for a vertical one), radius
/// `control_radius`; `content` on top. A bar button is never a focus stop: the bar does not take
/// the keyboard (03 §1.3).
pub fn panel_button(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    id: WidgetId,
    r: Rect,
    content: &ButtonContent<'_>,
    button: &PanelButton,
) {
    let theme = ctx.theme;
    let opacity: f32 = if button.enabled { 1.0 } else { 0.4 };
    let highlight = if button.vertical {
        let wide = button.highlight.clamp(0, r.size.w.max(0));
        rect(r.loc.x + (r.size.w - wide) / 2, r.loc.y, wide, r.size.h)
    } else {
        let high = button.highlight.clamp(0, r.size.h);
        rect(r.loc.x, r.loc.y + (r.size.h - high) / 2, r.size.w, high)
    };
    let level = button.level.unwrap_or_else(|| panel_button_level(ctx, id, button));
    let round = radii(theme.control_radius as f32);
    frame.fill((id, PART_HOVER), highlight, panel_highlight(theme, level), round);

    let middle_y = r.loc.y + r.size.h / 2;
    let colour = |label: &Label<'_>| faded(label.color.unwrap_or(theme.text), opacity);
    match content {
        ButtonContent::Glyph(glyph) | ButtonContent::Text(glyph) => {
            let at = text_rect(r.loc.x, r.size.w, middle_y, glyph.font);
            frame.text((id, PART_OWN), at, glyph.text, glyph.font, colour(glyph), Align::Centre);
        }
        // In a column the caption goes under the glyph.
        ButtonContent::GlyphCaption { glyph, caption } if button.vertical => {
            stack(frame, id, r, &[*glyph, *caption], colour);
        }
        ButtonContent::Stack(lines) => stack(frame, id, r, lines, colour),
        ButtonContent::GlyphCaption { glyph, caption } => {
            // The glyph gets a square of its size, as the bar measures it (03 §6.1).
            let glyph_w = glyph.font.size.round() as i32;
            let x = r.loc.x + button.padding;
            let at = text_rect(x, glyph_w, middle_y, glyph.font);
            frame.text((id, PART_OWN), at, glyph.text, glyph.font, colour(glyph), Align::Centre);
            let caption_x = x + glyph_w + PANEL_GLYPH_GAP;
            let caption_w = r.loc.x + r.size.w - button.padding - caption_x;
            let at = text_rect(caption_x, caption_w, middle_y, caption.font);
            frame.text(
                (id, PART_OWN + 1),
                at,
                caption.text,
                caption.font,
                colour(caption),
                Align::Start,
            );
        }
        ButtonContent::Icon { source, size } => {
            let at = rect(r.loc.x + (r.size.w - size) / 2, middle_y - size / 2, *size, *size);
            frame.icon((id, PART_OWN), at, source);
        }
        ButtonContent::Image { image, size } => {
            let at = rect(r.loc.x + (r.size.w - size) / 2, middle_y - size / 2, *size, *size);
            let style = ImageStyle {
                fit: Fit::Contain,
                opacity: (255.0 * opacity).round() as u8,
                ..ImageStyle::default()
            };
            frame.image((id, PART_OWN), at, *image, style);
        }
    }
    if button.enabled {
        frame.hit_with(id, r, CursorIcon::Pointer, button.opts);
    }
}

/// The leading picture of a list row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowIcon<'a> {
    /// A theme or window icon.
    Icon(&'a IconSource),
    /// A picture of the image store (a notification's app icon, a clipboard thumbnail).
    Image(ImageKey),
    /// A Nerd glyph (a mute toggle, a menu's check), in the text colour unless it says.
    Glyph(Label<'a>),
}

/// What a list row shows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowContent<'a> {
    pub icon: Option<RowIcon<'a>>,
    /// The icon's square: 16 (menus) to 32 (the history).
    pub icon_size: i32,
    pub title: &'a str,
    /// A second line under the title, dimmed (a stream's sink, a device's profile).
    pub subtitle: Option<&'a str>,
    /// Dimmed text against the row's end (a percentage, a shortcut), `trailing_width` wide: the
    /// owner measures it (widgets do not).
    pub trailing: Option<&'a str>,
    pub trailing_width: i32,
    /// The keyboard's current row of a list or a menu: `card_active` behind it.
    pub selected: bool,
    /// False: drawn at 40 % opacity and inert (a disabled menu item).
    pub enabled: bool,
    /// Whether the row is a focus stop of its own: false in lists that are one stop and move a
    /// selection instead (02 §12.8).
    pub focusable: bool,
}

impl Default for RowContent<'_> {
    fn default() -> Self {
        RowContent {
            icon: None,
            icon_size: 16,
            title: "",
            subtitle: None,
            trailing: None,
            trailing_width: 0,
            selected: false,
            enabled: true,
            focusable: false,
        }
    }
}

/// The room between a row's edges and its content.
pub const ROW_PADDING: i32 = 8;
/// The gap between a row's icon, its text and its trailing text.
pub const ROW_GAP: i32 = 10;

/// A list row in `r` (30 to 64 px tall): the selection and the hover highlight behind the icon,
/// the title (with the subtitle under it, the two centred together) and the trailing text. It is
/// a hit when enabled, and a focus stop when `focusable`.
pub fn list_row(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, content: &RowContent<'_>) {
    let theme = ctx.theme;
    let live = content.enabled;
    let opacity: f32 = if live { 1.0 } else { 0.4 };
    let radius = theme.control_radius as f32;
    rings(frame, ctx, id, r, radius, None, live && content.focusable);
    let selection = if content.selected { theme.active } else { OFF };
    frame.fill((id, PART_BODY), r, selection, radii(radius));
    hover(frame, ctx, id, r, radii(radius), live);

    let middle_y = r.loc.y + r.size.h / 2;
    let mut x = r.loc.x + ROW_PADDING;
    let end = r.loc.x + r.size.w - ROW_PADDING;
    if let Some(icon) = &content.icon {
        let size = content.icon_size.clamp(1, r.size.h.max(1));
        let at = rect(x, middle_y - size / 2, size, size);
        match icon {
            RowIcon::Icon(source) => frame.icon((id, PART_OWN), at, source),
            RowIcon::Image(image) => {
                let style = ImageStyle {
                    fit: Fit::Contain,
                    opacity: (255.0 * opacity).round() as u8,
                    ..ImageStyle::default()
                };
                frame.image((id, PART_OWN), at, *image, style);
            }
            RowIcon::Glyph(glyph) => {
                let colour = faded(glyph.color.unwrap_or(theme.text), opacity);
                let at = text_rect(x, size, middle_y, glyph.font);
                frame.text((id, PART_OWN), at, glyph.text, glyph.font, colour, Align::Centre);
            }
        }
        x += size + ROW_GAP;
    }
    let mut text_end = end;
    if let Some(trailing) = content.trailing {
        let w = content.trailing_width.clamp(0, (end - x).max(0));
        let font = theme.font(TextStyle::Caption);
        let at = text_rect(end - w, w, middle_y, font);
        frame.text(
            (id, PART_OWN + 3),
            at,
            trailing,
            font,
            faded(theme.text_dim, opacity),
            Align::End,
        );
        text_end = end - w - ROW_GAP;
    }
    let title_font = theme.font(TextStyle::Body);
    let text_w = text_end - x;
    match content.subtitle {
        Some(subtitle) => {
            let caption_font = theme.font(TextStyle::Caption);
            let (title_h, caption_h) = (line(title_font), line(caption_font));
            let top = middle_y - (title_h + caption_h) / 2;
            frame.text(
                (id, PART_OWN + 1),
                rect(x, top, text_w.max(0), title_h),
                content.title,
                title_font,
                faded(theme.text, opacity),
                Align::Start,
            );
            frame.text(
                (id, PART_OWN + 2),
                rect(x, top + title_h, text_w.max(0), caption_h),
                subtitle,
                caption_font,
                faded(theme.text_dim, opacity),
                Align::Start,
            );
        }
        None => {
            frame.text(
                (id, PART_OWN + 1),
                text_rect(x, text_w, middle_y, title_font),
                content.title,
                title_font,
                faded(theme.text, opacity),
                Align::Start,
            );
        }
    }
    if live {
        frame.hit(id, r, CursorIcon::Pointer);
        if content.focusable {
            frame.stop(id, r);
        }
    }
}

/// The text of a count badge: the count, or "99+" past 99.
pub fn badge_text(n: u32) -> String {
    if n > 99 {
        "99+".to_owned()
    } else {
        n.to_string()
    }
}

/// The size of the badge of count `n`: a caption line tall, at least round, wide enough for its
/// digits (the panel font is monospaced, 0.6 of its size per digit, 02 §4.4), so a count's badge
/// never needs measuring.
pub fn badge_count_size(theme: &Theme, n: u32) -> (i32, i32) {
    let font = badge_font(theme);
    let h = line(font);
    let digits = badge_text(n).chars().count() as i32;
    let w = (digits as f32 * font.size * 0.6).ceil() as i32 + 6;
    (w.max(h), h)
}

fn badge_font(theme: &Theme) -> Font {
    Font {
        bold: true,
        ..theme.font(TextStyle::Caption)
    }
}

/// A count in a pill of `colour` in `r` (the media card's loop "1", a count on an icon); on the
/// accent the text is `on_accent`, on anything else black or white, whichever reads better. A
/// count of 0 draws nothing.
pub fn badge_count(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, n: u32, colour: Rgba) {
    if n == 0 {
        return;
    }
    let theme = ctx.theme;
    frame.fill((id, PART_BODY), r, colour, radii(r.size.h as f32 / 2.0));
    let text = if colour == theme.accent {
        theme.on_accent
    } else {
        on_colour(colour)
    };
    frame.text(
        (id, PART_OWN),
        r,
        &badge_text(n),
        badge_font(theme),
        text,
        Align::Centre,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        panel::theme::{PanelText, PanelTheme},
        ui::kit::{Prim, WidgetState},
    };

    fn fills(frame: &Frame) -> Vec<(Rect, Rgba)> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Fill { rect, color, .. } => Some((*rect, *color)),
                _ => None,
            })
            .collect()
    }

    fn texts(frame: &Frame) -> Vec<(Rect, String, Rgba)> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { rect, text, color, .. } => Some((*rect, text.clone(), *color)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_panel_button_is_the_bars_height_with_a_32_px_highlight() {
        let panel = PanelTheme::default();
        let theme = panel.kit();
        let id = 9;
        let r = rect(100, 0, 46, 46);
        let glyph = ButtonContent::Glyph(Label::new("\u{f303}", panel.font(PanelText::Glyph)));
        let draw = |state: &WidgetState, button: PanelButton| {
            let mut frame = Frame::new((400, 46).into());
            panel_button(&mut frame, &Ctx { theme: &theme, state }, id, r, &glyph, &button);
            frame
        };
        let idle = draw(&WidgetState::default(), PanelButton::default());
        assert_eq!(fills(&idle), vec![(rect(100, 7, 46, 32), OFF)]);
        assert_eq!(idle.hits.len(), 1);
        assert_eq!(idle.hits[0].rect, r, "the whole height, the screen's edge included");
        assert!(idle.stops.is_empty(), "the bar never takes the keyboard");
        let (at, text, colour) = &texts(&idle)[0];
        assert_eq!((text.as_str(), *colour), ("\u{f303}", theme.text));
        assert_eq!(at.loc.y + at.size.h / 2, 23, "centred in the strip");

        let hovered = WidgetState {
            hover: Some(id),
            ..Default::default()
        };
        assert_eq!(fills(&draw(&hovered, PanelButton::default()))[0].1, panel.card_hover);
        let pressed = WidgetState {
            pressed: Some(id),
            ..hovered.clone()
        };
        assert_eq!(
            fills(&draw(&pressed, PanelButton::default()))[0].1,
            theme.hover_overlay(true)
        );
        let open = PanelButton {
            open: true,
            ..PanelButton::default()
        };
        assert_eq!(fills(&draw(&hovered, open))[0].1, panel.card_active);

        // A tooltip is asked for through the hit.
        let tipped = draw(
            &WidgetState::default(),
            PanelButton {
                opts: HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                },
                ..PanelButton::default()
            },
        );
        assert!(tipped.hits[0].opts.tooltip);

        // Disabled: faded and inert, no highlight on hover.
        let stale = draw(
            &hovered,
            PanelButton {
                enabled: false,
                ..PanelButton::default()
            },
        );
        assert!(stale.hits.is_empty());
        assert_eq!(fills(&stale)[0].1, OFF);
        assert_eq!(texts(&stale)[0].2, faded(theme.text, 0.4));
    }

    #[test]
    fn a_glyph_and_its_caption_sit_as_the_bar_measures_them() {
        let panel = PanelTheme::default();
        let theme = panel.kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let glyph = Label::new("\u{f0f3}", panel.font(PanelText::Glyph));
        let caption = Label::new("3", panel.font(PanelText::Caption)).color(panel.negative);
        let r = rect(500, 0, 12 + 16 + 4 + 10 + 12, 46);
        let mut frame = Frame::new((800, 46).into());
        panel_button(
            &mut frame,
            &ctx,
            1,
            r,
            &ButtonContent::GlyphCaption { glyph, caption },
            &PanelButton::default(),
        );
        let texts = texts(&frame);
        assert_eq!((texts[0].0.loc.x, texts[0].0.size.w), (512, 16));
        assert_eq!((texts[1].0.loc.x, texts[1].0.size.w), (532, 10));
        assert_eq!(texts[1].2, panel.negative);
    }

    #[test]
    fn a_button_of_a_column_is_inset_from_its_sides_and_stacks_its_caption() {
        let panel = PanelTheme::default();
        let theme = panel.kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let column = PanelButton {
            vertical: true,
            ..PanelButton::default()
        };
        // A cell 40 long in a bar 46 wide: the highlight is 32 wide, centred, and as long as the
        // cell; the hit is the whole cell, the screen's edge included.
        let r = rect(0, 200, 46, 40);
        let glyph = Label::new("\u{f0f3}", panel.font(PanelText::Glyph));
        let mut frame = Frame::new((46, 720).into());
        panel_button(&mut frame, &ctx, 1, r, &ButtonContent::Glyph(glyph), &column);
        assert_eq!(fills(&frame), vec![(rect(7, 200, 32, 40), OFF)]);
        assert_eq!(frame.hits[0].rect, r);
        let (at, _, _) = &texts(&frame)[0];
        assert_eq!((at.loc.x, at.size.w, at.loc.y + at.size.h / 2), (0, 46, 220), "centred both ways");

        // A caption goes under its glyph, both centred across the bar, the pair centred along it.
        let caption = Label::new("100%", panel.font(PanelText::Caption)).color(panel.negative);
        let (glyph_line, caption_line) = (line(glyph.font), line(caption.font));
        let r = rect(0, 300, 46, 12 + glyph_line + caption_line);
        let mut frame = Frame::new((46, 720).into());
        panel_button(
            &mut frame,
            &ctx,
            2,
            r,
            &ButtonContent::GlyphCaption { glyph, caption },
            &column,
        );
        let drawn = texts(&frame);
        assert_eq!(drawn.len(), 2);
        assert_eq!(drawn[0].0, rect(0, 306, 46, glyph_line));
        assert_eq!(drawn[1].0, rect(0, 306 + glyph_line, 46, caption_line));
        assert_eq!((drawn[1].1.as_str(), drawn[1].2), ("100%", panel.negative));
        assert_eq!(stack_height([glyph.font, caption.font]), glyph_line + caption_line);

        // Stacked lines (the clock): one under the other, centred; never more than six.
        let font = panel.font(PanelText::Body);
        let lines = [Label::new("12", font), Label::new("56", font)];
        let r = rect(0, 600, 46, 60);
        let mut frame = Frame::new((46, 720).into());
        panel_button(&mut frame, &ctx, 3, r, &ButtonContent::Stack(&lines), &column);
        let drawn = texts(&frame);
        let h = line(font);
        assert_eq!(
            drawn.iter().map(|(at, text, _)| (*at, text.as_str())).collect::<Vec<_>>(),
            vec![
                (rect(0, 630 - h, 46, h), "12"),
                (rect(0, 630, 46, h), "56"),
            ]
        );
        let many = [Label::new("a", font); 9];
        let mut frame = Frame::new((46, 720).into());
        panel_button(&mut frame, &ctx, 4, rect(0, 0, 46, 400), &ButtonContent::Stack(&many), &column);
        assert_eq!(texts(&frame).len(), STACK_LINES);
        // In a row a stack is drawn the same way, and a caption stays beside its glyph.
        let mut frame = Frame::new((400, 46).into());
        panel_button(
            &mut frame,
            &ctx,
            5,
            rect(100, 0, 60, 46),
            &ButtonContent::Stack(&lines),
            &PanelButton::default(),
        );
        assert_eq!(fills(&frame), vec![(rect(100, 7, 60, 32), OFF)]);
        assert_eq!(texts(&frame).len(), 2);
    }

    #[test]
    fn the_highlight_fades_between_its_levels() {
        let panel = PanelTheme::default();
        let theme = panel.kit();
        assert_eq!(panel_highlight(&theme, LEVEL_IDLE), OFF);
        assert_eq!(panel_highlight(&theme, LEVEL_HOVER), panel.card_hover);
        assert_eq!(panel_highlight(&theme, LEVEL_OPEN), panel.card_active);
        assert_eq!(panel_highlight(&theme, 7.0), panel.card_active);
        assert_eq!(panel_highlight(&theme, f32::NAN), OFF);
        // Half-way from nothing to the hover colour: the same colour at half its alpha, not a
        // darker one.
        let half = panel_highlight(&theme, 0.5);
        assert_eq!(
            (half.r, half.g, half.b),
            (panel.card_hover.r, panel.card_hover.g, panel.card_hover.b)
        );
        assert_eq!(half.a, (f32::from(panel.card_hover.a) / 2.0).round() as u8);

        // The owner's tween: 120 ms from hover to open.
        let id = 4;
        let hovered = WidgetState {
            hover: Some(id),
            ..Default::default()
        };
        let ctx = Ctx {
            theme: &theme,
            state: &hovered,
        };
        let mut anim = AnimState::default();
        let at = Duration::from_secs(2);
        let closed = PanelButton::default();
        let open = PanelButton { open: true, ..closed };
        assert_eq!(panel_button_anim(&mut anim, &ctx, id, &closed, at), LEVEL_HOVER);
        let moving = panel_button_anim(&mut anim, &ctx, id, &open, at + Duration::from_millis(60));
        assert_eq!(moving, LEVEL_HOVER, "the tween starts when the target changes");
        let moving = panel_button_anim(&mut anim, &ctx, id, &open, at + Duration::from_millis(120));
        assert!(moving > LEVEL_HOVER && moving < LEVEL_OPEN, "{moving}");
        let done = panel_button_anim(&mut anim, &ctx, id, &open, at + Duration::from_millis(180));
        assert_eq!(done, LEVEL_OPEN);
    }

    #[test]
    fn a_list_row_lays_out_its_parts_and_shows_its_states() {
        let panel = PanelTheme::default();
        let theme = panel.kit();
        let id = 77;
        let r = rect(10, 100, 380, 44);
        let icon = IconSource::default();
        let content = RowContent {
            icon: Some(RowIcon::Icon(&icon)),
            icon_size: 28,
            title: "Firefox",
            subtitle: Some("Speakers"),
            trailing: Some("45%"),
            trailing_width: 32,
            ..RowContent::default()
        };
        let draw = |state: &WidgetState, content: &RowContent<'_>| {
            let mut frame = Frame::new((400, 300).into());
            list_row(&mut frame, &Ctx { theme: &theme, state }, id, r, content);
            frame
        };
        let idle = draw(&WidgetState::default(), &content);
        let icon_rect = idle.prims.iter().find_map(|prim| match prim {
            Prim::Icon { rect, .. } => Some(*rect),
            _ => None,
        });
        assert_eq!(icon_rect, Some(rect(18, 108, 28, 28)));
        let texts = texts(&idle);
        // Title and subtitle from after the icon, stacked round the middle; the percentage at
        // the end, dimmed.
        assert_eq!(texts[0].1, "45%");
        assert_eq!((texts[0].0.loc.x, texts[0].0.size.w), (382 - 32, 32));
        assert_eq!(texts[0].2, theme.text_dim);
        assert_eq!((texts[1].1.as_str(), texts[1].0.loc.x), ("Firefox", 18 + 28 + ROW_GAP));
        assert_eq!(texts[1].0.loc.x + texts[1].0.size.w, 382 - 32 - ROW_GAP);
        assert_eq!(texts[2].0.loc.y, texts[1].0.loc.y + texts[1].0.size.h);
        assert!(r.contains_rect(texts[1].0) && r.contains_rect(texts[2].0));
        assert_eq!(idle.hits[0].rect, r);
        assert!(idle.stops.is_empty(), "a row of a list that is one stop");

        // Selected, hovered: the selection behind the hover highlight.
        let hovered = WidgetState {
            hover: Some(id),
            ..Default::default()
        };
        let selected = RowContent {
            selected: true,
            ..content
        };
        let shown = fills(&draw(&hovered, &selected));
        assert_eq!(&shown[2..], &[(r, theme.active), (r, theme.hover)]);
        // The same elements whatever the state.
        let keys = |frame: &Frame| frame.prims.iter().map(Prim::key).collect::<Vec<_>>();
        assert_eq!(keys(&draw(&hovered, &selected)), keys(&idle));

        // Focusable: a stop; disabled: faded and inert.
        let focusable = draw(
            &WidgetState::default(),
            &RowContent {
                focusable: true,
                ..content
            },
        );
        assert_eq!(focusable.stops.len(), 1);
        let disabled = draw(
            &hovered,
            &RowContent {
                enabled: false,
                focusable: true,
                ..content
            },
        );
        assert!(disabled.hits.is_empty() && disabled.stops.is_empty());
        assert_eq!(fills(&disabled)[3].1, OFF, "no hover highlight");
    }

    #[test]
    fn a_count_badge_fits_its_digits() {
        let theme = PanelTheme::default().kit();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        assert_eq!(badge_text(0), "0");
        assert_eq!(badge_text(7), "7");
        assert_eq!(badge_text(99), "99");
        assert_eq!(badge_text(100), "99+");
        let (w1, h) = badge_count_size(&theme, 1);
        assert_eq!(w1, h, "a single digit is a circle");
        let (w3, _) = badge_count_size(&theme, 1000);
        assert!(w3 > w1);

        let r = rect(0, 0, w1, h);
        let mut frame = Frame::new((50, 50).into());
        badge_count(&mut frame, &ctx, 1, r, 1, theme.accent);
        assert_eq!(fills(&frame), vec![(r, theme.accent)]);
        assert_eq!(texts(&frame)[0].2, theme.on_accent);
        let mut frame = Frame::new((50, 50).into());
        badge_count(&mut frame, &ctx, 1, r, 3, theme.danger);
        assert_eq!(texts(&frame)[0].2, on_colour(theme.danger));
        let mut frame = Frame::new((50, 50).into());
        badge_count(&mut frame, &ctx, 1, r, 0, theme.accent);
        assert!(frame.prims.is_empty());
    }
}
