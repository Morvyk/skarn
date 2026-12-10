//! The widgets: functions that append a widget's primitives, hit rectangle and focus stop to a
//! [`Frame`].
//!
//! Every widget with a [`WidgetId`] draws its visual states from the [`WidgetState`]:
//!
//! * hovered: the theme's `hover` colour laid over it, with 0x30 more alpha while it is also
//!   pressed (as decorations highlight their buttons);
//! * selected (tiles) or capturing / in conflict (chips): a 3 px ring in the accent (or danger)
//!   colour around it, tiles also a check badge;
//! * focused, once the keyboard has been used: a 2 px ring of the text colour at 60 % opacity,
//!   3 px outside it;
//! * disabled (buttons): drawn at 40 % opacity, neither clickable nor focusable.
//!
//! Rings are a larger rounded fill behind an opaque one — the gap in the card's colour, or the
//! selection ring — with the widget on top, the way the window border patches are drawn, so no
//! stroke primitive is needed. Each primitive's part number within its widget is fixed (see
//! the `PART_*` constants), which keeps its render element the same from frame to frame.
//!
//! A widget is made of the same primitives in every [`WidgetState`]: the rings and the hover
//! highlight are there all the time, transparent while they are off. The damage tracker damages
//! every element whose place in the element list changes, so a highlight that came and went
//! would damage everything drawn between the widget it left and the one it reached; this way a
//! hover or focus change only changes two colours.

pub mod dropdown;
pub mod menu;
pub mod tooltip;
pub mod calendar;
pub mod entry;
pub mod grid;
pub mod list;

use smithay::input::pointer::CursorIcon;

use super::{
    centred, faded, grow, inset, on_colour, rect, widget_id, Align, Axis, Frame, Rect, ScrollArea, TextStyle, Theme,
    ThumbKey, WidgetId, WidgetState,
};
use crate::decor::{buttons::Glyph, IconSource, Rgba};

pub mod progress;
pub mod row;
pub mod slider;
pub mod tabs;

/// The outer ring: keyboard focus.
const PART_FOCUS: u8 = 0;
/// The ring inside it: selection, or the gap between the focus ring and the widget.
const PART_RING: u8 = 1;
/// The widget's background.
const PART_BODY: u8 = 2;
/// The hover highlight.
const PART_HOVER: u8 = 3;
/// Widget-specific parts start here.
const PART_OWN: u8 = 4;

/// Width of the selection ring around tiles and chips.
pub const SELECTION_RING: i32 = 3;
/// Gap between a widget and its focus ring.
pub const FOCUS_GAP: i32 = 3;
/// Width of the focus ring.
pub const FOCUS_RING: i32 = 2;
/// How far rings reach outside a widget: whatever is closer than this to a focused widget may
/// be covered by its ring.
pub const RING_REACH: i32 = FOCUS_GAP + FOCUS_RING;

/// Padding between a tile's edge and its picture.
pub const TILE_PADDING: i32 = 6;
/// Height of buttons.
pub const BUTTON_HEIGHT: i32 = 36;
/// Size of a switch's track.
const TRACK: (i32, i32) = (36, 20);
/// Gap between a switch's track and its label.
const SWITCH_GAP: i32 = 10;
/// Width of a scroll view's scrollbar.
pub const SCROLLBAR: i32 = 4;

/// What widgets are drawn with.
#[derive(Clone, Copy, Debug)]
pub struct Ctx<'a> {
    pub theme: &'a Theme,
    pub state: &'a WidgetState,
}

impl Ctx<'_> {
    fn hovered(&self, id: WidgetId) -> bool {
        self.state.hover == Some(id)
    }

    fn pressed(&self, id: WidgetId) -> bool {
        self.state.pressed == Some(id) && self.state.hover == Some(id)
    }

    fn focus_ring(&self, id: WidgetId) -> bool {
        self.state.focus_visible && self.state.focused == Some(id)
    }
}

/// Uniform corner radii.
fn radii(radius: f32) -> [f32; 4] {
    [radius.max(0.0); 4]
}

/// What a state that is off is drawn in.
const OFF: Rgba = Rgba::rgba(0, 0, 0, 0);

/// The rings behind a widget at `r` with corner radius `radius`: the focus ring when it has
/// the keyboard's focus (and `live`: a disabled widget shows none), and `ring` (a selection
/// colour) or, around a focus ring, the gap in the card's colour.
fn rings(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, radius: f32, ring: Option<Rgba>, live: bool) {
    let focused = live && ctx.focus_ring(id);
    frame.fill(
        (id, PART_FOCUS),
        grow(r, RING_REACH),
        if focused { ctx.theme.text.with_alpha(153) } else { OFF },
        radii(radius + RING_REACH as f32),
    );
    // The selection ring and the gap are the same width, so one fill is either.
    let inner = match ring {
        Some(colour) => colour,
        None if focused => ctx.theme.card,
        None => OFF,
    };
    frame.fill(
        (id, PART_RING),
        grow(r, SELECTION_RING.max(FOCUS_GAP)),
        inner,
        radii(radius + SELECTION_RING.max(FOCUS_GAP) as f32),
    );
}

/// The hover highlight over a widget at `r` (none while it is not `live`).
fn hover(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, radii: [f32; 4], live: bool) {
    let colour = if live && ctx.hovered(id) {
        ctx.theme.hover_overlay(ctx.pressed(id))
    } else {
        OFF
    };
    frame.fill((id, PART_HOVER), r, colour, radii);
}

/// The dialog's card: its background with a 1 px edge in the outline colour.
pub fn card(frame: &mut Frame, ctx: &Ctx<'_>, r: Rect) {
    let id = widget_id("card");
    let radius = ctx.theme.radius as f32;
    frame.fill((id, 0), r, ctx.theme.outline.with_alpha(255), radii(radius));
    frame.fill((id, 1), inset(r, 1), ctx.theme.card, radii(radius - 1.0));
}

/// The width (logical pixels) of a card's rim at an output of `scale`: a whole number of
/// physical pixels, one below a scale of 2 (1 px at 1 and at 1.5, 2 px at 2).
pub fn rim_width(scale: f64) -> f32 {
    let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    (scale.floor().max(1.0) / scale) as f32
}

/// A card with a rim: `fill` rounded by `radius` in `r` (part 0 of `id`), and on it a hairline
/// of `rim` along its edge (part 1), for an output of `scale`.
///
/// The rim is one stroke inside the card, not a card of `rim` with a smaller one of `fill`
/// nested in it: two nested fills round to whole pixels each on their own, which at a
/// fractional scale leaves the ring two pixels wide on two sides and one on the others, and the
/// ring of a translucent `rim` lies on whatever is behind the card (the bare desktop, inside the
/// hole of the card's own shadow: a pale seam around it). The stroke is [`rim_width`] wide, over
/// the card's own colour, the same on every side.
pub fn rimmed_card(frame: &mut Frame, id: WidgetId, r: Rect, fill: Rgba, rim: Rgba, radius: f32, scale: f64) {
    use super::shape::{Paint, Shape};
    frame.fill((id, 0), r, fill, radii(radius));
    frame.shape(
        (id, 1),
        r,
        Shape::Stroke {
            radii: radii(radius),
            width: rim_width(scale),
            paint: Paint::Solid(rim),
        },
    );
}

/// A line of text; `color` defaults to the text colour.
pub fn label(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    r: Rect,
    text: &str,
    style: TextStyle,
    color: Option<Rgba>,
    align: Align,
) {
    let key = (widget_id(text), 0);
    frame.text(
        key,
        r,
        text,
        ctx.theme.font(style),
        color.unwrap_or(ctx.theme.text),
        align,
    );
}

/// A section heading: `title` in capitals, dimmed.
pub fn section(frame: &mut Frame, ctx: &Ctx<'_>, r: Rect, title: &str) {
    let title = title.to_uppercase();
    label(
        frame,
        ctx,
        r,
        &title,
        TextStyle::Heading,
        Some(ctx.theme.text_dim),
        Align::Start,
    );
}

/// A 1 px rule across `r` (its height is ignored), in the outline colour.
pub fn separator(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect) {
    frame.fill(
        (id, PART_BODY),
        rect(r.loc.x, r.loc.y, r.size.w, 1),
        ctx.theme.outline.with_alpha(255),
        [0.0; 4],
    );
}

/// How a button looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    /// The dialog's main action, in the accent colour.
    Primary,
    /// Every other action.
    Secondary,
}

/// A push button labelled `text`.
pub fn button(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, text: &str, kind: ButtonKind, enabled: bool) {
    let theme = ctx.theme;
    let radius = theme.radius.min(r.size.h / 2) as f32;
    let (background, foreground) = match kind {
        ButtonKind::Primary => (theme.accent, theme.on_accent),
        ButtonKind::Secondary => (theme.tile, theme.text),
    };
    let opacity = if enabled { 1.0 } else { 0.4 };
    rings(frame, ctx, id, r, radius, None, enabled);
    frame.fill((id, PART_BODY), r, faded(background, opacity), radii(radius));
    hover(frame, ctx, id, r, radii(radius), enabled);
    frame.text(
        (id, PART_OWN),
        inset(r, 8),
        text,
        theme.font(TextStyle::Strong),
        faded(foreground, opacity),
        Align::Centre,
    );
    if enabled {
        frame.hit(id, r, CursorIcon::Pointer);
        frame.stop(id, r);
    }
}

/// The height of a switch's first line: the label's line, or the track where that is taller.
fn switch_line(theme: &Theme) -> i32 {
    theme.line(TextStyle::Body).max(TRACK.1)
}

/// The height of a switch row, with or without a caption line.
pub fn switch_height(theme: &Theme, caption: bool) -> i32 {
    switch_line(theme) + if caption { theme.line(TextStyle::Caption) } else { 0 }
}

/// The width of a switch row whose label gets `label` pixels.
pub fn switch_width(label: i32) -> i32 {
    TRACK.0 + SWITCH_GAP + label.max(0)
}

/// A switch with `text` beside it (and `caption` under that): the whole row toggles it.
pub fn switch(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, text: &str, caption: Option<&str>, on: bool) {
    let theme = ctx.theme;
    let body = theme.line(TextStyle::Body);
    let first = switch_line(theme);
    let top = r.loc.y + (r.size.h - switch_height(theme, caption.is_some())) / 2;
    // The track and the label share the first line.
    let track = rect(r.loc.x, top + (first - TRACK.1) / 2, TRACK.0, TRACK.1);
    let radius = (TRACK.1 / 2) as f32;
    rings(frame, ctx, id, track, radius, None, true);
    let (track_colour, knob_colour) = if on {
        (theme.accent, theme.on_accent)
    } else {
        (theme.tile, theme.text_dim)
    };
    frame.fill((id, PART_BODY), track, track_colour, radii(radius));
    hover(frame, ctx, id, track, radii(radius), true);
    let knob = TRACK.1 - 6;
    let knob_x = if on {
        track.loc.x + TRACK.0 - 3 - knob
    } else {
        track.loc.x + 3
    };
    frame.fill(
        (id, PART_OWN),
        rect(knob_x, track.loc.y + 3, knob, knob),
        knob_colour,
        radii(knob as f32 / 2.0),
    );
    let text_x = r.loc.x + TRACK.0 + SWITCH_GAP;
    let text_w = r.size.w - TRACK.0 - SWITCH_GAP;
    frame.text(
        (id, PART_OWN + 1),
        rect(text_x, top + (first - body) / 2, text_w, body),
        text,
        theme.font(TextStyle::Body),
        theme.text,
        Align::Start,
    );
    if let Some(caption) = caption {
        frame.text(
            (id, PART_OWN + 2),
            rect(text_x, top + first, text_w, theme.line(TextStyle::Caption)),
            caption,
            theme.font(TextStyle::Caption),
            theme.text_dim,
            Align::Start,
        );
    }
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// What a tile shows.
#[derive(Clone, Copy, Debug)]
pub struct TileContent<'a> {
    /// The live picture.
    pub thumb: ThumbKey,
    /// The height of the picture slot (the tile's width minus its padding wide).
    pub thumb_height: i32,
    /// What the slot shows while there is no picture.
    pub placeholder: Glyph,
    /// The first caption line, bold.
    pub title: &'a str,
    /// The second caption line, dimmed.
    pub subtitle: &'a str,
    /// An icon before the title.
    pub icon: Option<&'a IconSource>,
}

/// Gap between a tile's picture and its caption.
const TILE_CAPTION_GAP: i32 = 8;
/// Size of the icon before a tile's title.
const TILE_ICON: i32 = 16;
/// Size of the check badge on a selected tile.
const CHECK_BADGE: i32 = 22;
/// Size of the close button on a tile of the window switcher, and how far it keeps from the
/// corner of the picture.
pub const TILE_CLOSE: i32 = 24;
const TILE_CLOSE_MARGIN: i32 = 4;

/// The height of a tile whose picture slot is `thumb_height` high.
pub fn tile_height(theme: &Theme, thumb_height: i32) -> i32 {
    TILE_PADDING
        + thumb_height
        + TILE_CAPTION_GAP
        + theme.line(TextStyle::Strong)
        + theme.line(TextStyle::Caption)
        + TILE_PADDING
}

/// Where a tile at `r` shows its picture.
pub fn tile_slot(r: Rect, thumb_height: i32) -> Rect {
    rect(
        r.loc.x + TILE_PADDING,
        r.loc.y + TILE_PADDING,
        r.size.w - 2 * TILE_PADDING,
        thumb_height,
    )
}

/// A tile's background, rings, picture and hover highlight; returns the picture's slot.
fn tile_picture(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    id: WidgetId,
    r: Rect,
    content: &TileContent<'_>,
    selected: bool,
) -> Rect {
    let theme = ctx.theme;
    let radius = theme.radius as f32;
    rings(frame, ctx, id, r, radius, selected.then_some(theme.accent), true);
    frame.fill((id, PART_BODY), r, theme.tile, radii(radius));
    let slot = tile_slot(r, content.thumb_height);
    let inner = radii((radius - TILE_PADDING as f32).max(3.0));
    frame.fill((id, PART_OWN), slot, theme.outline.with_alpha(255), inner);
    frame.thumb(
        (id, PART_OWN + 1),
        slot,
        content.thumb,
        inner,
        content.placeholder,
        theme.text_dim,
    );
    hover(frame, ctx, id, r, radii(radius), true);
    slot
}

/// A selectable tile: a live picture with a two-line caption; `selected` adds the accent ring
/// and a check badge.
pub fn tile(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, content: &TileContent<'_>, selected: bool) {
    let theme = ctx.theme;
    let slot = tile_picture(frame, ctx, id, r, content, selected);

    let strong = theme.line(TextStyle::Strong);
    let caption_x = r.loc.x + TILE_PADDING + 2;
    let caption_w = r.size.w - 2 * (TILE_PADDING + 2);
    let title_y = slot.loc.y + slot.size.h + TILE_CAPTION_GAP;
    let mut text_x = caption_x;
    if let Some(icon) = content.icon {
        let size = TILE_ICON.min(strong);
        frame.icon(
            (id, PART_OWN + 2),
            rect(caption_x, title_y + (strong - size) / 2, size, size),
            icon,
        );
        text_x += size + 6;
    }
    let text_w = caption_w - (text_x - caption_x);
    frame.text(
        (id, PART_OWN + 3),
        rect(text_x, title_y, text_w, strong),
        content.title,
        theme.font(TextStyle::Strong),
        theme.text,
        Align::Start,
    );
    frame.text(
        (id, PART_OWN + 4),
        rect(text_x, title_y + strong, text_w, theme.line(TextStyle::Caption)),
        content.subtitle,
        theme.font(TextStyle::Caption),
        theme.text_dim,
        Align::Start,
    );
    if selected {
        let badge = rect(
            slot.loc.x + slot.size.w - CHECK_BADGE - 4,
            slot.loc.y + 4,
            CHECK_BADGE,
            CHECK_BADGE,
        );
        frame.fill((id, PART_OWN + 5), badge, theme.accent, radii(CHECK_BADGE as f32 / 2.0));
        frame.glyph((id, PART_OWN + 6), inset(badge, 5), Glyph::Check, theme.on_accent);
    }
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// The height of a [`switch_tile`] whose picture slot is `thumb_height` high: with its title line
/// under the picture, or without one.
pub fn switch_tile_height(theme: &Theme, thumb_height: i32, title: bool) -> i32 {
    let caption = if title {
        TILE_CAPTION_GAP + theme.line(TextStyle::Strong)
    } else {
        0
    };
    TILE_PADDING + thumb_height + caption + TILE_PADDING
}

/// A tile of the window switcher: a live picture, and with `title` set one caption line under it
/// (`content.title` beside `content.icon`, ellipsised); `selected` rings it in the accent colour.
/// The subtitle and the check badge of [`tile`] are not drawn.
pub fn switch_tile(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    id: WidgetId,
    r: Rect,
    content: &TileContent<'_>,
    selected: bool,
    title: bool,
) {
    let theme = ctx.theme;
    let slot = tile_picture(frame, ctx, id, r, content, selected);
    if title {
        let strong = theme.line(TextStyle::Strong);
        let caption_x = r.loc.x + TILE_PADDING + 2;
        let caption_w = r.size.w - 2 * (TILE_PADDING + 2);
        let title_y = slot.loc.y + slot.size.h + TILE_CAPTION_GAP;
        let mut text_x = caption_x;
        if let Some(icon) = content.icon {
            let size = TILE_ICON.min(strong);
            frame.icon(
                (id, PART_OWN + 2),
                rect(caption_x, title_y + (strong - size) / 2, size, size),
                icon,
            );
            text_x += size + 6;
        }
        frame.text(
            (id, PART_OWN + 3),
            rect(text_x, title_y, caption_w - (text_x - caption_x), strong),
            content.title,
            theme.font(TextStyle::Strong),
            theme.text,
            Align::Start,
        );
    }
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// Where the close button of a tile at `r` is: the top right corner of its picture.
pub fn tile_close_rect(r: Rect, thumb_height: i32) -> Rect {
    let slot = tile_slot(r, thumb_height);
    rect(
        slot.loc.x + slot.size.w - TILE_CLOSE - TILE_CLOSE_MARGIN,
        slot.loc.y + TILE_CLOSE_MARGIN,
        TILE_CLOSE,
        TILE_CLOSE,
    )
}

/// The close button of the tile at `r` ([`switch_tile`]): widget `id`, a round one over the
/// corner of the picture ([`tile_close_rect`]), in front of the tile for the pointer. It always
/// takes the pointer there, and shows when `shown` (the pointer is on its tile): the card's
/// colour with the close glyph, the danger colour once the pointer is on the button itself. Its
/// parts are always in the frame, transparent while it does not show, as a hover highlight's
/// are: a part that came and went would move every element behind it in the order they are
/// drawn in, the scrim included, and the whole output would be drawn again. It is no focus
/// stop: the keys are the tiles'.
pub fn tile_close(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, thumb_height: i32, shown: bool) {
    let theme = ctx.theme;
    let at = tile_close_rect(r, thumb_height);
    let (back, mark) = if ctx.hovered(id) {
        (theme.danger, on_colour(theme.danger))
    } else if shown {
        (theme.card.with_alpha(255), theme.text)
    } else {
        (OFF, OFF)
    };
    let pressed = if ctx.pressed(id) {
        theme.hover_overlay(true)
    } else {
        OFF
    };
    let round = radii(TILE_CLOSE as f32 / 2.0);
    frame.fill((id, PART_BODY), at, back, round);
    frame.fill((id, PART_HOVER), at, pressed, round);
    frame.glyph((id, PART_OWN), inset(at, 7), Glyph::Close, mark);
    frame.hit(id, at, CursorIcon::Pointer);
}

/// What a chip shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipState {
    /// A value.
    Normal,
    /// Waiting for input: ringed in the accent colour.
    Capturing,
    /// A value that cannot be used: ringed in the danger colour.
    Conflict,
    /// No value: dimmed text.
    Empty,
}

/// A focusable value, such as the trigger of a shortcut.
pub fn chip(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, text: &str, state: ChipState) {
    let theme = ctx.theme;
    let radius = theme.radius.min(r.size.h / 2) as f32;
    let ring = match state {
        ChipState::Capturing => Some(theme.accent),
        ChipState::Conflict => Some(theme.danger),
        ChipState::Normal | ChipState::Empty => None,
    };
    rings(frame, ctx, id, r, radius, ring, true);
    frame.fill((id, PART_BODY), r, theme.tile, radii(radius));
    hover(frame, ctx, id, r, radii(radius), true);
    let color = if state == ChipState::Empty {
        theme.text_dim
    } else {
        theme.text
    };
    frame.text(
        (id, PART_OWN),
        inset(r, 8),
        text,
        theme.font(TextStyle::Body),
        color,
        Align::Centre,
    );
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// How an [`icon_button`] looks and whether it works.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's toolbar (SHOT.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IconButton {
    pub glyph: Glyph,
    pub kind: ButtonKind,
    /// The tool in use: ringed in the accent colour.
    pub selected: bool,
    /// False: drawn at 40 % opacity, neither clickable nor focusable (an empty undo stack).
    pub enabled: bool,
}

/// A button showing a glyph instead of a label: a toolbar's tools and actions.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's toolbar (SHOT.7).
pub fn icon_button(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, button: IconButton) {
    let theme = ctx.theme;
    let radius = theme.radius.min(r.size.h / 2) as f32;
    let (background, foreground) = match button.kind {
        ButtonKind::Primary => (theme.accent, theme.on_accent),
        ButtonKind::Secondary => (theme.tile, theme.text),
    };
    let opacity = if button.enabled { 1.0 } else { 0.4 };
    let ring = button.selected.then_some(theme.accent);
    rings(frame, ctx, id, r, radius, ring, button.enabled);
    frame.fill((id, PART_BODY), r, faded(background, opacity), radii(radius));
    hover(frame, ctx, id, r, radii(radius), button.enabled);
    // 20 of a 36 px button, as the glyphs of the titlebar buttons sit in theirs.
    let padding = r.size.w.min(r.size.h) * 2 / 9;
    frame.glyph(
        (id, PART_OWN),
        inset(r, padding),
        button.glyph,
        faded(foreground, opacity),
    );
    if button.enabled {
        frame.hit(id, r, CursorIcon::Pointer);
        frame.stop(id, r);
    }
}

/// A colour to choose (a palette entry): a disc of `color`, with an edge in the outline colour
/// that shows a colour close to the card's; the current one is ringed in the text colour, which
/// stands out from the card whatever the palette.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's toolbar (SHOT.7).
pub fn swatch(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, color: Rgba, selected: bool) {
    let theme = ctx.theme;
    let radius = r.size.w.min(r.size.h) as f32 / 2.0;
    rings(frame, ctx, id, r, radius, selected.then_some(theme.text), true);
    frame.fill((id, PART_BODY), r, theme.outline.with_alpha(255), radii(radius));
    frame.fill((id, PART_OWN), inset(r, 1), color, radii(radius - 1.0));
    hover(frame, ctx, id, r, radii(radius), true);
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// A width to choose: a chip with a dot `diameter` logical pixels across in the text colour
/// (kept inside the chip); the current one is ringed in the accent colour.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's toolbar (SHOT.7).
pub fn dot(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, diameter: i32, selected: bool) {
    let theme = ctx.theme;
    let radius = theme.radius.min(r.size.h / 2) as f32;
    rings(frame, ctx, id, r, radius, selected.then_some(theme.accent), true);
    frame.fill((id, PART_BODY), r, theme.tile, radii(radius));
    hover(frame, ctx, id, r, radii(radius), true);
    let diameter = diameter.clamp(1, (r.size.w.min(r.size.h) - 8).max(1));
    frame.fill(
        (id, PART_OWN),
        centred(r, (diameter, diameter).into()),
        theme.text,
        radii(diameter as f32 / 2.0),
    );
    frame.hit(id, r, CursorIcon::Pointer);
    frame.stop(id, r);
}

/// A 1 px rule down `r` (its width is ignored), in the outline colour: between a toolbar's
/// groups.
#[cfg_attr(not(test), allow(dead_code))] // The screenshot tool's toolbar (SHOT.7).
pub fn vseparator(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect) {
    frame.fill(
        (id, PART_BODY),
        rect(r.loc.x, r.loc.y, 1, r.size.h),
        ctx.theme.outline.with_alpha(255),
        [0.0; 4],
    );
}

/// A small pill with `text` in the accent colour (a "NEW" marker).
pub fn badge(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, text: &str) {
    let theme = ctx.theme;
    frame.fill((id, PART_BODY), r, theme.accent, radii(r.size.h as f32 / 2.0));
    frame.text(
        (id, PART_OWN),
        inset(r, 4),
        text,
        theme.font(TextStyle::Heading),
        theme.on_accent,
        Align::Centre,
    );
}

/// A scroll view: `content` lays out `content_height` pixels of content starting at the `y` it
/// is given (the viewport's top minus the scroll offset), and everything it adds is cut to
/// `viewport`. The offset is the state's, clamped to the content; a 4 px scrollbar appears when
/// the content does not fit.
pub fn scroll_view(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    id: WidgetId,
    viewport: Rect,
    content_height: i32,
    content: impl FnOnce(&mut Frame, i32),
) {
    let mut area = ScrollArea {
        id,
        viewport,
        content_height,
        offset: 0,
        axis: Axis::Vertical,
        content_width: viewport.size.w,
    };
    area.offset = ctx.state.scroll_offset(id).clamp(0, area.max_offset());
    let (offset, max) = (area.offset, area.max_offset());
    frame.scrolls.push(area);
    frame.clipped(id, viewport, |frame| content(frame, viewport.loc.y - offset));
    if max > 0 {
        let h = viewport.size.h;
        let bar = (h * h / content_height.max(1)).clamp(24.min(h), h);
        let y = viewport.loc.y + ((h - bar) as i64 * offset as i64 / max as i64) as i32;
        frame.fill(
            (id, PART_BODY),
            rect(viewport.loc.x + viewport.size.w - SCROLLBAR - 2, y, SCROLLBAR, bar),
            ctx.theme.text_dim.with_alpha(0x80),
            radii(SCROLLBAR as f32 / 2.0),
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::{decor::DecorationsConfig, ui::kit::Prim};

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    /// The fills that show (not the parts of states that are off).
    fn fills(frame: &Frame) -> Vec<(Rect, Rgba)> {
        frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Fill { rect, color, .. } if color.a > 0 => Some((*rect, *color)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_rimmed_card_is_one_fill_and_a_stroke_of_whole_physical_pixels() {
        use crate::ui::kit::shape::{Paint, Shape, ShapeKey};

        // One physical pixel below a scale of 2, two from 2, three from 3.
        for (scale, physical) in [(1.0, 1.0), (1.25, 1.0), (1.5, 1.0), (1.75, 1.0), (2.0, 2.0), (3.0, 3.0)] {
            let width = f64::from(rim_width(scale)) * scale;
            assert!((width - physical).abs() < 1e-3, "{scale}: {width}");
        }
        assert_eq!(rim_width(0.0), 1.0);
        assert_eq!(rim_width(f64::NAN), 1.0);

        let (fill, rim) = (Rgba::rgba(0x20, 0x23, 0x26, 0xf0), Rgba::rgba(0xff, 0xff, 0xff, 0x14));
        let id = widget_id("card/rimmed");
        let r = rect(8, 1386, 2544, 46);
        let mut frame = Frame::new((2560, 1440).into());
        rimmed_card(&mut frame, id, r, fill, rim, 14.0, 1.5);
        // The card's colour over all of it: nothing of the rim's colour is under the card or
        // around it.
        assert_eq!(fills(&frame), vec![(r, fill)]);
        let stroke = match &frame.prims[1] {
            Prim::Shape { key, rect, shape, .. } => {
                assert_eq!((*key, *rect), ((id, 1), r), "in front of the fill, over the same box");
                *shape
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(frame.prims.len(), 2);
        match stroke {
            Shape::Stroke { radii, width, paint } => {
                assert_eq!(radii, [14.0; 4]);
                assert!((f64::from(width) * 1.5 - 1.0).abs() < 1e-3);
                assert_eq!(paint, Paint::Solid(rim));
            }
            other => panic!("{other:?}"),
        }
        // Rasterised at 1.5, the rim is as wide on every side: one pixel of the rim's colour
        // along each edge of the texture, and none in the second row or column.
        let key = ShapeKey::new(&stroke, r.size, (3816, 69).into());
        let image = key.rasterise().expect("drawn");
        let alpha = |x: i32, y: i32| image.pixels[(y * 3816 + x) as usize * 4 + 3];
        let (mid_x, mid_y) = (1908, 34);
        let edge = [alpha(mid_x, 0), alpha(mid_x, 68), alpha(0, mid_y), alpha(3815, mid_y)];
        assert!(edge.iter().all(|a| *a == edge[0] && *a > 0), "{edge:?}");
        let inside = [alpha(mid_x, 1), alpha(mid_x, 67), alpha(1, mid_y), alpha(3814, mid_y)];
        assert!(inside.iter().all(|a| *a <= 1), "{inside:?}");
        assert_eq!(alpha(mid_x, mid_y), 0, "nothing over the card's middle");
    }

    #[test]
    fn a_button_shows_its_states() {
        let theme = theme();
        let id = widget_id("button/ok");
        let r = rect(100, 100, 96, BUTTON_HEIGHT);
        let draw = |state: &WidgetState, enabled: bool| {
            let mut frame = Frame::new((400, 300).into());
            button(
                &mut frame,
                &Ctx { theme: &theme, state },
                id,
                r,
                "OK",
                ButtonKind::Primary,
                enabled,
            );
            frame
        };

        let idle = draw(&WidgetState::default(), true);
        assert_eq!(fills(&idle), vec![(r, theme.accent)]);
        assert_eq!(idle.hits.len(), 1);
        assert_eq!(idle.stops.len(), 1);
        // The label is in front of everything else.
        match idle.prims.last() {
            Some(Prim::Text { color, align, .. }) => {
                assert_eq!(*color, theme.on_accent);
                assert_eq!(*align, Align::Centre);
            }
            other => panic!("{other:?}"),
        }

        let hovered = draw(
            &WidgetState {
                hover: Some(id),
                ..Default::default()
            },
            true,
        );
        assert_eq!(fills(&hovered)[1], (r, theme.hover));
        let pressed = draw(
            &WidgetState {
                hover: Some(id),
                pressed: Some(id),
                ..Default::default()
            },
            true,
        );
        assert_eq!(fills(&pressed)[1].1.a, theme.hover.a + 0x30);
        // Pressed, but the pointer moved off: only the button, no highlight.
        let away = draw(
            &WidgetState {
                pressed: Some(id),
                ..Default::default()
            },
            true,
        );
        assert_eq!(fills(&away).len(), 1);

        // Focus without keyboard use shows nothing; with it, the ring, the gap, the button.
        let focused = WidgetState {
            focused: Some(id),
            ..Default::default()
        };
        assert_eq!(fills(&draw(&focused, true)).len(), 1);
        let ringed = draw(
            &WidgetState {
                focus_visible: true,
                ..focused
            },
            true,
        );
        let ringed = fills(&ringed);
        assert_eq!(ringed[0], (grow(r, RING_REACH), theme.text.with_alpha(153)));
        assert_eq!(ringed[1], (grow(r, FOCUS_GAP), theme.card));
        assert_eq!(ringed[2], (r, theme.accent));

        // Disabled: faded, and neither clickable nor focusable.
        let disabled = draw(&WidgetState::default(), false);
        assert_eq!(fills(&disabled), vec![(r, faded(theme.accent, 0.4))]);
        assert!(disabled.hits.is_empty() && disabled.stops.is_empty());
    }

    #[test]
    fn widgets_keep_their_shape_in_every_state() {
        let theme = theme();
        let id = widget_id("widget");
        let icon = IconSource::default();
        let content = TileContent {
            thumb: ThumbKey(id),
            thumb_height: 100,
            placeholder: Glyph::Window,
            title: "Title",
            subtitle: "App",
            icon: Some(&icon),
        };
        let r = rect(50, 50, 200, 150);
        let draw = |state: &WidgetState, which: usize| {
            let mut frame = Frame::new((400, 400).into());
            let ctx = Ctx { theme: &theme, state };
            match which {
                0 => button(&mut frame, &ctx, id, r, "OK", ButtonKind::Secondary, true),
                1 => switch(&mut frame, &ctx, id, r, "Switch", Some("Caption"), false),
                2 => tile(&mut frame, &ctx, id, r, &content, false),
                3 => chip(&mut frame, &ctx, id, r, "Ctrl+A", ChipState::Normal),
                4 => icon_button(
                    &mut frame,
                    &ctx,
                    id,
                    r,
                    IconButton {
                        glyph: Glyph::Pen,
                        kind: ButtonKind::Secondary,
                        selected: false,
                        enabled: true,
                    },
                ),
                5 => swatch(&mut frame, &ctx, id, r, Rgba::rgb(255, 0, 0), false),
                _ => dot(&mut frame, &ctx, id, r, 6, false),
            }
            // What the damage tracker compares: which element, where, in which order.
            frame
                .prims
                .iter()
                .map(|prim| (prim.key(), prim.rect(), std::mem::discriminant(prim)))
                .collect::<Vec<_>>()
        };
        let states = [
            WidgetState::default(),
            WidgetState {
                hover: Some(id),
                ..Default::default()
            },
            WidgetState {
                hover: Some(id),
                pressed: Some(id),
                ..Default::default()
            },
            WidgetState {
                focused: Some(id),
                focus_visible: true,
                ..Default::default()
            },
        ];
        for which in 0..7 {
            let shape = draw(&states[0], which);
            for state in &states[1..] {
                assert_eq!(draw(state, which), shape, "widget {which} in {state:?}");
            }
        }
    }

    #[test]
    fn a_selected_tile_is_ringed_and_badged() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let id = widget_id("tile/output/DP-1");
        let icon = IconSource::default();
        let content = TileContent {
            thumb: ThumbKey(id),
            thumb_height: 130,
            placeholder: Glyph::Monitor,
            title: "DELL U2723QE",
            subtitle: "DP-1",
            icon: Some(&icon),
        };
        let height = tile_height(&theme, 130);
        assert_eq!(height, 6 + 130 + 8 + 17 + 15 + 6);
        let r = rect(24, 100, 232, height);
        let mut plain = Frame::new((600, 400).into());
        tile(&mut plain, &ctx, id, r, &content, false);
        let mut selected = Frame::new((600, 400).into());
        tile(&mut selected, &ctx, id, r, &content, true);

        assert_eq!(fills(&plain)[0], (r, theme.tile));
        assert_eq!(fills(&selected)[0], (grow(r, SELECTION_RING), theme.accent));
        let glyphs = |frame: &Frame| {
            frame
                .prims
                .iter()
                .filter(|prim| {
                    matches!(
                        prim,
                        Prim::Glyph {
                            glyph: Glyph::Check,
                            ..
                        }
                    )
                })
                .count()
        };
        assert_eq!((glyphs(&plain), glyphs(&selected)), (0, 1));
        // The picture sits in the padded slot, the caption below it, all inside the tile.
        let slot = tile_slot(r, 130);
        assert!(selected
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Thumb { rect, .. } if *rect == slot)));
        for prim in &selected.prims {
            if ![PART_FOCUS, PART_RING].contains(&prim.key().1) {
                assert!(r.contains_rect(prim.rect()), "{prim:?} leaves the tile");
            }
        }
        // Every part has its own key.
        let keys: HashSet<_> = selected.prims.iter().map(Prim::key).collect();
        assert_eq!(keys.len(), selected.prims.len());
    }

    #[test]
    fn a_scroll_view_clamps_its_offset_and_cuts_its_content() {
        let theme = theme();
        let id = widget_id("scroll");
        let viewport = rect(0, 100, 300, 200);
        let lay_out = |offset: i32, content_height: i32| {
            let mut state = WidgetState::default();
            state.scroll.insert(id, offset);
            let ctx = Ctx {
                theme: &theme,
                state: &state,
            };
            let mut frame = Frame::new((300, 400).into());
            let mut top = None;
            scroll_view(&mut frame, &ctx, id, viewport, content_height, |frame, y| {
                top = Some(y);
                frame.fill((1, 0), rect(10, y, 100, content_height), Rgba::rgb(1, 2, 3), [0.0; 4]);
            });
            (frame, top.unwrap())
        };

        let (frame, top) = lay_out(150, 500);
        assert_eq!(top, 100 - 150);
        assert_eq!(frame.scroll_area(id).unwrap().offset, 150);
        assert_eq!(frame.prims[0].clip(), Some(viewport));
        // A scrollbar outside the clip, proportional to the part shown.
        let Prim::Fill { rect: bar, clip, .. } = &frame.prims[1] else {
            panic!("no scrollbar")
        };
        assert_eq!(*clip, None);
        assert_eq!(bar.size.h, 200 * 200 / 500);
        assert_eq!(bar.loc.y, 100 + (200 - 80) * 150 / 300);

        // Beyond the end, the offset stops at the bottom of the content; before the start at 0.
        assert_eq!(lay_out(10_000, 500).0.scroll_area(id).unwrap().offset, 300);
        assert_eq!(lay_out(-5, 500).1, 100);
        // Content that fits does not scroll and has no scrollbar.
        let (fits, top) = lay_out(50, 150);
        assert_eq!(top, 100);
        assert_eq!(fits.prims.len(), 1);
    }

    #[test]
    fn switches_and_chips_are_whole_rows_for_the_pointer() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let row = rect(24, 500, 220, switch_height(&theme, true));
        let mut frame = Frame::new((600, 600).into());
        switch(
            &mut frame,
            &ctx,
            7,
            row,
            "Show cursor",
            Some("In the shared picture"),
            true,
        );
        assert_eq!(frame.hits[0].rect, row);
        let track = fills(&frame)[0];
        assert_eq!(track.1, theme.accent);
        assert!(row.contains_rect(track.0));
        // Switched on: the knob at the track's right end.
        let knob = fills(&frame)[1].0;
        assert!(knob.loc.x > track.0.loc.x + track.0.size.w / 2);

        let mut frame = Frame::new((600, 600).into());
        chip(
            &mut frame,
            &ctx,
            8,
            rect(300, 20, 160, 32),
            "Super+R",
            ChipState::Conflict,
        );
        assert_eq!(
            fills(&frame)[0],
            (grow(rect(300, 20, 160, 32), SELECTION_RING), theme.danger)
        );
        let mut frame = Frame::new((600, 600).into());
        chip(
            &mut frame,
            &ctx,
            8,
            rect(300, 20, 160, 32),
            "Not assigned",
            ChipState::Empty,
        );
        let text = frame.prims.iter().find(|prim| matches!(prim, Prim::Text { .. }));
        assert!(matches!(text, Some(Prim::Text { color, .. }) if *color == theme.text_dim));
    }

    #[test]
    fn toolbar_widgets_show_the_current_choice() {
        let theme = theme();
        let state = WidgetState::default();
        let ctx = Ctx {
            theme: &theme,
            state: &state,
        };
        let id = widget_id("tool/pen");
        let r = rect(10, 10, 36, 36);
        let icon = |selected: bool, enabled: bool, kind: ButtonKind| {
            let mut frame = Frame::new((200, 100).into());
            let button = IconButton {
                glyph: Glyph::Pen,
                kind,
                selected,
                enabled,
            };
            icon_button(&mut frame, &ctx, id, r, button);
            frame
        };
        let glyph = |frame: &Frame| {
            frame.prims.iter().find_map(|prim| match prim {
                Prim::Glyph { rect, glyph, color, .. } => Some((*rect, *glyph, *color)),
                _ => None,
            })
        };

        // A tool: its glyph in the text colour, centred with 8 px around it; ringed in use.
        let idle = icon(false, true, ButtonKind::Secondary);
        assert_eq!(fills(&idle), vec![(r, theme.tile)]);
        assert_eq!(glyph(&idle), Some((inset(r, 8), Glyph::Pen, theme.text)));
        assert_eq!((idle.hits.len(), idle.stops.len()), (1, 1));
        let selected = icon(true, true, ButtonKind::Secondary);
        assert_eq!(fills(&selected)[0], (grow(r, SELECTION_RING), theme.accent));
        // Done is a primary button; an empty undo stack a faded, dead one.
        let primary = icon(false, true, ButtonKind::Primary);
        assert_eq!(fills(&primary), vec![(r, theme.accent)]);
        assert_eq!(glyph(&primary).unwrap().2, theme.on_accent);
        let disabled = icon(false, false, ButtonKind::Secondary);
        assert_eq!(glyph(&disabled).unwrap().2, faded(theme.text, 0.4));
        assert!(disabled.hits.is_empty() && disabled.stops.is_empty());

        // A swatch: the colour inside a 1 px edge; the current one ringed in the text colour.
        let red = Rgba::rgb(230, 20, 20);
        let r = rect(10, 10, 24, 24);
        let mut frame = Frame::new((200, 100).into());
        swatch(&mut frame, &ctx, id, r, red, false);
        assert_eq!(
            fills(&frame),
            vec![(r, theme.outline.with_alpha(255)), (inset(r, 1), red)]
        );
        let mut frame = Frame::new((200, 100).into());
        swatch(&mut frame, &ctx, id, r, red, true);
        assert_eq!(fills(&frame)[0], (grow(r, SELECTION_RING), theme.text));
        assert_eq!(frame.hits[0].rect, r);

        // A width: its dot centred in the chip, never larger than the chip leaves room for.
        let r = rect(0, 0, 28, 28);
        let dot_of = |diameter: i32, selected: bool| {
            let mut frame = Frame::new((200, 100).into());
            dot(&mut frame, &ctx, id, r, diameter, selected);
            fills(&frame)
        };
        assert_eq!(
            dot_of(6, false),
            vec![(r, theme.tile), (rect(11, 11, 6, 6), theme.text)]
        );
        assert_eq!(dot_of(100, false)[1].0, rect(4, 4, 20, 20));
        assert_eq!(dot_of(0, false)[1].0.size, (1, 1).into());
        assert_eq!(dot_of(6, true)[0], (grow(r, SELECTION_RING), theme.accent));

        // A vertical rule a pixel wide.
        let mut frame = Frame::new((200, 100).into());
        vseparator(&mut frame, &ctx, id, rect(50, 4, 9, 28));
        assert_eq!(fills(&frame), vec![(rect(50, 4, 1, 28), theme.outline.with_alpha(255))]);
    }
}
