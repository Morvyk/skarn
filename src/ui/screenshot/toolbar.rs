//! The screenshot editor's toolbar, its card (03 §7.5): one row of 36 px controls with 4 px
//! gaps,
//!
//! ```text
//! [caption]  select pen arrow rect ellipse text | ● ● ● ● ● ● ● ● | ∙ • ● | undo redo | OCR copy save | ✓ ✕
//! ```
//!
//! wrapped into two rows (the tools, the palette and the widths; then the actions) where the
//! output is too narrow for one, and placed by the selection: centred under it, else above it,
//! else inside its bottom edge, as the old QML tool placed it.

use smithay::utils::{Logical, Point, Size};

use crate::{
    decor::{buttons::Glyph, Rgba},
    screenshot::annotate::Tool,
    ui::{
        kit::{
            rect, widget_id,
            widgets::{card, dot, icon_button, swatch, vseparator, ButtonKind, Ctx, IconButton},
            Align, Frame, TextStyle, Theme, WidgetId, WidgetState,
        },
        strings,
    },
};

/// The height of the controls, and the gap between them.
pub const ROW: i32 = 36;
pub const GAP: i32 = 4;
/// Padding inside the card.
pub const PAD: i32 = 6;
/// How far the card keeps from the selection and from the edges of its output.
pub const MARGIN: i32 = 8;
/// A palette entry's slot and its disc.
const SWATCH_SLOT: i32 = 26;
const SWATCH: i32 = 22;
/// A width chip.
const DOT_CHIP: i32 = 30;
/// A separator's slot (the rule in its middle).
const SEPARATOR: i32 = 9;
/// The widest the caption gets before it is ellipsised.
const CAPTION_MAX: i32 = 260;
/// How much wider than the row the output must be for one row: 16 px either side.
const WRAP_MARGIN: i32 = 2 * 16;

/// The tools in toolbar order, with their glyphs.
pub const TOOLS: [(Tool, Glyph); 6] = [
    (Tool::Select, Glyph::Select),
    (Tool::Pen, Glyph::Pen),
    (Tool::Arrow, Glyph::Arrow),
    (Tool::Rectangle, Glyph::Rectangle),
    (Tool::Ellipse, Glyph::Ellipse),
    (Tool::Text, Glyph::Text),
];

const TOOL_BASE: WidgetId = widget_id("screenshot/tool");
const COLOR_BASE: WidgetId = widget_id("screenshot/color");
const WIDTH_BASE: WidgetId = widget_id("screenshot/width");
pub const UNDO: WidgetId = widget_id("screenshot/undo");
pub const REDO: WidgetId = widget_id("screenshot/redo");
pub const OCR: WidgetId = widget_id("screenshot/ocr");
pub const COPY: WidgetId = widget_id("screenshot/copy");
pub const SAVE: WidgetId = widget_id("screenshot/save");
pub const DONE: WidgetId = widget_id("screenshot/done");
pub const CANCEL: WidgetId = widget_id("screenshot/cancel");
const SEPARATORS: WidgetId = widget_id("screenshot/separator");
const CAPTION: WidgetId = widget_id("screenshot/caption");

/// The widget of tool `index` ([`TOOLS`]), palette entry `index`, width `index`.
pub fn tool_id(index: usize) -> WidgetId {
    TOOL_BASE.wrapping_add(index as u64)
}

pub fn color_id(index: usize) -> WidgetId {
    COLOR_BASE.wrapping_add(index as u64)
}

pub fn width_id(index: usize) -> WidgetId {
    WIDTH_BASE.wrapping_add(index as u64)
}

/// What the toolbar shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Toolbar<'a> {
    /// For an IPC request: the program asking ("Screenshot for <program>").
    pub caption: Option<&'a str>,
    pub tool: Tool,
    pub colors: &'a [Rgba],
    pub color: usize,
    pub widths: &'a [f32],
    pub width: usize,
    pub can_undo: bool,
    pub can_redo: bool,
    /// Copy works: Skarn can set the clipboard (03 §11).
    pub clipboard: bool,
}

/// What a toolbar control does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Tool(Tool),
    Color(usize),
    Width(usize),
    Undo,
    Redo,
    Ocr,
    Copy,
    Save,
    Done,
    Cancel,
}

/// The control widget `id` is, among `toolbar`'s.
pub fn control(toolbar: &Toolbar<'_>, id: WidgetId) -> Option<Control> {
    if let Some(index) = (0..TOOLS.len()).find(|index| tool_id(*index) == id) {
        return Some(Control::Tool(TOOLS[index].0));
    }
    if let Some(index) = (0..toolbar.colors.len()).find(|index| color_id(*index) == id) {
        return Some(Control::Color(index));
    }
    if let Some(index) = (0..toolbar.widths.len()).find(|index| width_id(*index) == id) {
        return Some(Control::Width(index));
    }
    Some(match id {
        UNDO => Control::Undo,
        REDO => Control::Redo,
        OCR => Control::Ocr,
        COPY => Control::Copy,
        SAVE => Control::Save,
        DONE => Control::Done,
        CANCEL => Control::Cancel,
        _ => return None,
    })
}

/// One item of a row, its width and how it is drawn.
enum Item<'a> {
    Caption(&'a str, i32),
    Button(WidgetId, IconButton),
    Swatch(usize, Rgba),
    Dot(usize, i32),
    Separator(u8),
}

impl Item<'_> {
    fn width(&self) -> i32 {
        match self {
            Item::Caption(_, w) => *w,
            Item::Button(..) => ROW,
            Item::Swatch(..) => SWATCH_SLOT,
            Item::Dot(..) => DOT_CHIP,
            Item::Separator(_) => SEPARATOR,
        }
    }
}

fn row_width(items: &[Item<'_>]) -> i32 {
    let widths: i32 = items.iter().map(Item::width).sum();
    widths + GAP * (items.len() as i32 - 1).max(0)
}

/// The toolbar's rows: the first (the caption, the tools, the palette and the widths) and the
/// second (the actions), which follow the first in one row when there is room.
fn rows<'a>(toolbar: &Toolbar<'a>, theme: &Theme) -> (Vec<Item<'a>>, Vec<Item<'a>>) {
    let button = |glyph: Glyph, kind: ButtonKind, selected: bool, enabled: bool| IconButton {
        glyph,
        kind,
        selected,
        enabled,
    };
    let mut first = Vec::new();
    if let Some(caption) = toolbar.caption {
        let chars = caption.chars().count() as f32;
        let w = (chars * theme.font(TextStyle::Body).size * 0.55).ceil() as i32 + 8;
        first.push(Item::Caption(caption, w.clamp(40, CAPTION_MAX)));
    }
    for (index, (tool, glyph)) in TOOLS.into_iter().enumerate() {
        first.push(Item::Button(
            tool_id(index),
            button(glyph, ButtonKind::Secondary, tool == toolbar.tool, true),
        ));
    }
    first.push(Item::Separator(0));
    for (index, colour) in toolbar.colors.iter().enumerate() {
        first.push(Item::Swatch(index, *colour));
    }
    first.push(Item::Separator(1));
    for (index, width) in toolbar.widths.iter().enumerate() {
        first.push(Item::Dot(index, width.round() as i32));
    }
    let second = vec![
        Item::Button(
            UNDO,
            button(Glyph::Undo, ButtonKind::Secondary, false, toolbar.can_undo),
        ),
        Item::Button(
            REDO,
            button(Glyph::Redo, ButtonKind::Secondary, false, toolbar.can_redo),
        ),
        Item::Separator(3),
        Item::Button(OCR, button(Glyph::Ocr, ButtonKind::Secondary, false, true)),
        Item::Button(
            COPY,
            button(Glyph::Copy, ButtonKind::Secondary, false, toolbar.clipboard),
        ),
        Item::Button(SAVE, button(Glyph::Save, ButtonKind::Secondary, false, true)),
        Item::Separator(4),
        Item::Button(DONE, button(Glyph::Check, ButtonKind::Primary, false, true)),
        Item::Button(CANCEL, button(Glyph::Close, ButtonKind::Secondary, false, true)),
    ];
    (first, second)
}

/// Lays `items` out left to right from (`x`, `y`).
fn place(frame: &mut Frame, ctx: &Ctx<'_>, toolbar: &Toolbar<'_>, items: &[Item<'_>], x: i32, y: i32) {
    let mut x = x;
    for item in items {
        let w = item.width();
        let slot = rect(x, y, w, ROW);
        match item {
            Item::Caption(text, _) => {
                frame.text(
                    (CAPTION, 0),
                    slot,
                    text,
                    ctx.theme.font(TextStyle::Body),
                    ctx.theme.text,
                    Align::Start,
                );
            }
            Item::Button(id, button) => icon_button(frame, ctx, *id, slot, *button),
            Item::Swatch(index, colour) => {
                let disc = rect(x + (w - SWATCH) / 2, y + (ROW - SWATCH) / 2, SWATCH, SWATCH);
                swatch(frame, ctx, color_id(*index), disc, *colour, *index == toolbar.color);
            }
            Item::Dot(index, diameter) => {
                let chip = rect(x, y + (ROW - DOT_CHIP) / 2, DOT_CHIP, DOT_CHIP);
                dot(frame, ctx, width_id(*index), chip, *diameter, *index == toolbar.width);
            }
            Item::Separator(part) => {
                let line = rect(x + w / 2, y + 6, 1, ROW - 12);
                vseparator(frame, ctx, SEPARATORS.wrapping_add(u64::from(*part)), line);
            }
        }
        x += w + GAP;
    }
}

/// The toolbar for a host output of logical size `host`: one row, or two where one does not
/// fit with 16 px to spare on either side.
pub fn layout(toolbar: &Toolbar<'_>, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
    let ctx = Ctx { theme, state };
    let (first, second) = rows(toolbar, theme);
    let one_row = row_width(&first) + GAP + SEPARATOR + GAP + row_width(&second);
    let wrap = WRAP_MARGIN + one_row + 2 * PAD > host.w;
    let (width, height) = if wrap {
        (row_width(&first).max(row_width(&second)), 2 * ROW + GAP)
    } else {
        (one_row, ROW)
    };
    let mut frame = Frame::new((width + 2 * PAD, height + 2 * PAD).into());
    let bounds = frame.bounds();
    card(&mut frame, &ctx, bounds);
    place(&mut frame, &ctx, toolbar, &first, PAD, PAD);
    if wrap {
        place(&mut frame, &ctx, toolbar, &second, PAD, PAD + ROW + GAP);
    } else {
        let x = PAD + row_width(&first) + GAP;
        place(&mut frame, &ctx, toolbar, &[Item::Separator(2)], x, PAD);
        place(&mut frame, &ctx, toolbar, &second, x + SEPARATOR + GAP, PAD);
    }
    frame
}

/// Where the card of size `card` goes on a host output of logical size `host` for `selection`
/// (host-local logical pixels), 03 §7.5: centred on the selection and kept [`MARGIN`] from the
/// output's edges; [`MARGIN`] below the selection when it fits there, else above it, else inside
/// it, [`MARGIN`] above its bottom edge.
pub fn origin(
    host: Size<i32, Logical>,
    card: Size<i32, Logical>,
    selection: smithay::utils::Rectangle<f64, Logical>,
) -> Point<i32, Logical> {
    let centre = selection.loc.x + selection.size.w / 2.0;
    let x = (centre - f64::from(card.w) / 2.0).round() as i32;
    let x = x.min(host.w - MARGIN - card.w).max(MARGIN);
    let top = selection.loc.y.floor() as i32;
    let bottom = (selection.loc.y + selection.size.h).ceil() as i32;
    let y = if bottom + MARGIN + card.h + MARGIN <= host.h {
        bottom + MARGIN
    } else if top - MARGIN - card.h >= MARGIN {
        top - MARGIN - card.h
    } else {
        bottom - MARGIN - card.h
    };
    (x, y).into()
}

/// The caption's text for the program `program` asking.
pub fn caption(program: &str) -> String {
    strings::screenshot_for(program)
}

#[cfg(test)]
mod tests {
    use smithay::utils::Rectangle;

    use super::*;
    use crate::{decor::DecorationsConfig, ui::kit::Prim};

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    const COLORS: [Rgba; 8] = [
        Rgba::rgb(0xda, 0x44, 0x53),
        Rgba::rgb(0xf6, 0x74, 0x00),
        Rgba::rgb(0xfd, 0xbc, 0x4b),
        Rgba::rgb(0x27, 0xae, 0x60),
        Rgba::rgb(0x3d, 0xae, 0xe9),
        Rgba::rgb(0x9b, 0x59, 0xb6),
        Rgba::rgb(0xfc, 0xfc, 0xfc),
        Rgba::rgb(0x23, 0x26, 0x29),
    ];

    fn toolbar() -> Toolbar<'static> {
        Toolbar {
            caption: None,
            tool: Tool::Pen,
            colors: &COLORS,
            color: 1,
            widths: &[2.0, 4.0, 8.0],
            width: 0,
            can_undo: true,
            can_redo: false,
            clipboard: false,
        }
    }

    #[test]
    fn one_row_where_it_fits_two_where_it_does_not() {
        let theme = theme();
        let wide = layout(&toolbar(), &theme, &WidgetState::default(), (1920, 1080).into());
        assert_eq!(wide.size.h, ROW + 2 * PAD);
        let narrow = layout(&toolbar(), &theme, &WidgetState::default(), (640, 480).into());
        assert_eq!(narrow.size.h, 2 * ROW + GAP + 2 * PAD);
        assert!(narrow.size.w + 2 * 16 <= 640 || narrow.size.w < wide.size.w);
        for frame in [&wide, &narrow] {
            for prim in &frame.prims {
                assert!(frame.bounds().contains_rect(prim.rect()), "{prim:?} leaves the card");
            }
            // Every control but the disabled ones (redo, copy) can be clicked and focused.
            let stops: Vec<WidgetId> = frame.stops.iter().map(|stop| stop.id).collect();
            assert_eq!(stops.len(), 6 + 8 + 3 + 1 + 2 + 2);
            assert!(!stops.contains(&REDO) && !stops.contains(&COPY));
            assert_eq!(stops.last(), Some(&CANCEL));
        }
    }

    #[test]
    fn copy_can_be_clicked_once_skarn_can_set_the_clipboard() {
        let theme = theme();
        let toolbar = Toolbar {
            clipboard: true,
            ..toolbar()
        };
        let frame = layout(&toolbar, &theme, &WidgetState::default(), (1920, 1080).into());
        let stops: Vec<WidgetId> = frame.stops.iter().map(|stop| stop.id).collect();
        assert_eq!(stops.len(), 6 + 8 + 3 + 1 + 3 + 2);
        let copy = stops.iter().position(|id| *id == COPY).expect("Copy takes the focus");
        assert_eq!(stops[copy - 1], OCR, "between OCR and Save");
        assert_eq!(stops[copy + 1], SAVE);
        assert_eq!(control(&toolbar, COPY), Some(Control::Copy));
    }

    #[test]
    fn controls_are_known_by_their_widgets() {
        let toolbar = toolbar();
        assert_eq!(control(&toolbar, tool_id(3)), Some(Control::Tool(Tool::Rectangle)));
        assert_eq!(control(&toolbar, color_id(7)), Some(Control::Color(7)));
        assert_eq!(control(&toolbar, width_id(2)), Some(Control::Width(2)));
        assert_eq!(control(&toolbar, width_id(3)), None, "three widths");
        assert_eq!(control(&toolbar, DONE), Some(Control::Done));
        assert_eq!(control(&toolbar, widget_id("card")), None);
    }

    #[test]
    fn the_caption_names_the_program() {
        let theme = theme();
        let toolbar = Toolbar {
            caption: Some("skarn"),
            ..toolbar()
        };
        let frame = layout(&toolbar, &theme, &WidgetState::default(), (1920, 1080).into());
        let texts: Vec<&str> = frame
            .prims
            .iter()
            .filter_map(|prim| match prim {
                Prim::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["skarn"]);
        assert_eq!(caption("skarn"), "Screenshot for skarn");
    }

    #[test]
    fn the_card_goes_below_above_or_inside_the_selection() {
        let host = Size::from((1920, 1080));
        let card = Size::from((600, 48));
        let sel = |x: f64, y: f64, w: f64, h: f64| Rectangle::new((x, y).into(), (w, h).into());
        // Below, centred.
        assert_eq!(origin(host, card, sel(500.0, 100.0, 400.0, 300.0)), (400, 408).into());
        // At the bottom of the output: above.
        assert_eq!(origin(host, card, sel(500.0, 700.0, 400.0, 360.0)), (400, 644).into());
        // The whole output: inside, above the bottom edge.
        assert_eq!(origin(host, card, sel(0.0, 0.0, 1920.0, 1080.0)), (660, 1024).into());
        // Near the left edge: kept 8 px from it.
        assert_eq!(origin(host, card, sel(0.0, 100.0, 100.0, 100.0)).x, MARGIN);
        assert_eq!(
            origin(host, card, sel(1900.0, 100.0, 20.0, 100.0)).x,
            1920 - MARGIN - 600
        );
    }
}
