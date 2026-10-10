//! A small retained widget kit for the dialogs Skarn draws itself.
//!
//! # Model
//!
//! A dialog is laid out by a pure function of its model, a [`WidgetState`] (what is hovered,
//! pressed, focused and scrolled) and a [`Theme`] into a [`Frame`]: a display list of
//! [`Prim`]itives, back to front, plus the rectangles input needs — [`Hit`]s for the pointer,
//! [`FocusStop`]s for the keyboard and the [`ScrollArea`]s. The widgets in [`widgets`] are
//! functions that append to a frame. Nothing is measured while laying out: text gets the line
//! height its style reserves ([`Theme::line`]) and is fitted into its rectangle (ellipsised if
//! it is too long) only when it is painted. The panel's surfaces, which size themselves to their
//! text, measure it while laying out ([`layout::LayoutCx`], [`measure::TextMeasure`]).
//!
//! A frame is kept until something it was built from changes, so hit testing and keyboard
//! navigation ([`nav`]) work on the cached frame and input never lays anything out again.
//! [`paint::Painter`] turns a frame into render elements with ids that stay the same from one
//! frame to the next and commit counters that only move when a primitive changes, so an idle
//! dialog damages nothing and a hover change damages only the widget it concerns.
//!
//! # Coordinates
//!
//! Everything in a frame is in whole logical pixels relative to the top-left corner of the
//! dialog's card. The painter places the card on the output and converts with the output's
//! (possibly fractional) scale, rounding both corners of every rectangle the way decorations
//! do, so neighbouring parts meet without seams and text lands on whole physical pixels.
//!
//! # Colours
//!
//! The [`Theme`] comes from `[decorations]`, so the dialogs look like the window frames around
//! them. Colours are straight 8-bit sRGB ([`Rgba`]) like the decoration colours; everything is
//! drawn as sRGB SDR content and converted for HDR outputs by the shaders, as decorations are.

pub mod image;
pub mod layout;
pub mod measure;
pub mod nav;
pub mod paint;
pub mod raster;
pub mod shape;
pub mod text;
pub mod text_edit;
pub mod time;
pub mod widgets;

pub use image::{Fit, ImageKey, RoundClip};
pub use shape::{Caps, Paint, Shape, SmallStops};
pub use text::{RichText, Span};

use std::{collections::HashMap, sync::Arc, time::Duration};

use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Point, Rectangle, Size},
};

use crate::{
    decor::{buttons::Glyph, DecorationsConfig, IconSource, Rgba},
    panel::theme::PanelTheme,
};

/// A widget's identity across frames: the hash of a stable key (see [`widget_id`]).
pub type WidgetId = u64;

/// A primitive's identity across frames: its widget and its part within the widget.
pub type PrimKey = (WidgetId, u8);

/// A rectangle in card-local logical pixels.
pub type Rect = Rectangle<i32, Logical>;

/// The id of the widget with the stable key `key` (`"tile/output/DP-1"`, `"button/share"`):
/// a 64-bit FNV-1a hash, so the same key gives the same id in every frame and every run.
pub const fn widget_id(key: &str) -> WidgetId {
    let bytes = key.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    hash
}

/// Which live picture a [`Prim::Thumb`] shows. The dialog that lays the thumbnail out chooses
/// the key (usually the id of the tile showing it) and hands the painter a
/// [`ThumbSource`](paint::ThumbSource) that knows the picture for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThumbKey(pub u64);

// ---- theme --------------------------------------------------------------------------------

/// The text styles of the dialogs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextStyle {
    /// A dialog's heading: 1.4 times the font size, bold.
    Title,
    /// Running text at the font size, in the configured weight.
    Body,
    /// Names and button labels: the font size, bold.
    Strong,
    /// Secondary lines: 0.9 times the font size, in the configured weight.
    Caption,
    /// Section headings and badges: 0.9 times the font size, bold.
    Heading,
}

/// A font: size (logical pixels), weight and family.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Font {
    pub size: f32,
    pub bold: bool,
    pub family: FontFamily,
}

/// Which configured family a [`Font`] uses. Only the choice travels in a frame, so `Font` stays
/// `Copy` and primitives stay cheap to compare; the names come from the config when the text is
/// measured or painted ([`Decorations::family_name`](crate::decor::Decorations::family_name)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FontFamily {
    /// `[decorations] font`: the dialogs and the titles (`""`: fontconfig's sans-serif).
    #[default]
    Ui,
    /// `[panel] font` ("JetBrainsMono Nerd Font").
    Panel,
    /// Nerd Font icon glyphs: the panel font when it is a Nerd Font, else the first installed of
    /// "Symbols Nerd Font Mono" and "Symbols Nerd Font", else the panel font anyway (02 §4.4;
    /// resolved once the fonts are loaded, see
    /// [`TextRenderer::glyphs_family`](crate::decor::text::TextRenderer::glyphs_family)).
    Glyphs,
}

/// Line height relative to the font size, the one [`TextRenderer`](crate::decor::text::TextRenderer)
/// rasterises with, so the lines a layout reserves are the lines text is drawn in.
pub(crate) const LINE_HEIGHT_SCALE: f32 = 1.25;

/// The dialogs' colours, corner radius and font, from `[decorations]`.
///
/// Built from the sanitised config ([`Decorations::config`](crate::decor::Decorations::config))
/// and rebuilt whenever [`Decorations::generation`](crate::decor::Decorations::generation)
/// moves, so a config reload restyles an open dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct Theme {
    /// The card's background: `active_background`, opaque.
    pub card: Rgba,
    /// Tiles, chips and secondary buttons: `inactive_background`, opaque.
    pub tile: Rgba,
    /// Text: `active_text`.
    pub text: Rgba,
    /// Secondary text: `inactive_text`.
    pub text_dim: Rgba,
    /// Primary buttons, selections and switched-on switches: `accent` (contract A4; no longer
    /// `active_border`, which is only a border).
    pub accent: Rgba,
    /// Text and glyphs on [`Theme::accent`]: black or white, whichever contrasts more with it.
    pub on_accent: Rgba,
    /// The overlay over a hovered widget: `button_hover` (pressed: 0x30 more alpha).
    pub hover: Rgba,
    /// Conflicts and warnings: `close_hover`.
    pub danger: Rgba,
    /// The card's edge and empty picture slots: `inactive_border`.
    pub outline: Rgba,
    /// What dims the screen behind a dialog: black at half opacity.
    pub scrim: Rgba,
    /// Corner radius of cards, tiles and buttons: `corner_radius` clamped to 6..=16.
    pub radius: i32,
    /// The font size everything is measured in (`font_size`, logical pixels).
    pub font_size: f32,
    /// Whether body text is bold (`bold`).
    pub bold: bool,
    /// The [`Decorations::generation`](crate::decor::Decorations::generation) this theme was
    /// built from.
    pub generation: u64,
    /// The family of every font of the theme: [`FontFamily::Ui`] for the dialogs,
    /// [`FontFamily::Panel`] for the panel.
    pub family: FontFamily,
    /// A selection, an open button, the current tab.
    pub active: Rgba,
    /// Dividers, and the tracks of sliders and rings.
    pub divider: Rgba,
    /// Warnings and middling readings.
    pub warning: Rgba,
    /// Success.
    pub positive: Rgba,
    /// The colour of drop shadows: black at 40 %.
    pub shadow: Rgba,
    /// Corner radius of buttons and cells (the dialogs round them as their cards, the panel less).
    pub control_radius: i32,
}

/// Black at 40 %: the drop shadow of every card (02 §3.2, a constant, 02 §13.3).
const SHADOW: Rgba = Rgba::rgba(0, 0, 0, 0x66);

impl Theme {
    /// The theme for the (sanitised) decorations config `config` of generation `generation`.
    ///
    /// The tokens the dialogs did not have are derived, so they keep their look: `active` is the
    /// accent at 25 %, `divider` the outline, `warning` and `positive` Breeze Dark's, and buttons
    /// are rounded like cards.
    pub fn new(config: &DecorationsConfig, generation: u64) -> Theme {
        let accent = config.accent.with_alpha(255);
        let radius = config.corner_radius.clamp(6, 16);
        Theme {
            card: config.active_background.with_alpha(255),
            tile: config.inactive_background.with_alpha(255),
            text: config.active_text,
            text_dim: config.inactive_text,
            accent,
            on_accent: on_colour(accent),
            hover: config.button_hover,
            danger: config.close_hover,
            outline: config.inactive_border,
            scrim: Rgba::rgba(0, 0, 0, 0x80),
            radius,
            font_size: config.font_size,
            bold: config.bold,
            generation,
            family: FontFamily::Ui,
            active: accent.with_alpha(0x40),
            divider: config.inactive_border,
            warning: Rgba::rgb(0xf6, 0x74, 0x00),
            positive: Rgba::rgb(0x27, 0xae, 0x60),
            shadow: SHADOW,
            control_radius: radius,
        }
    }

    /// The panel's palette (03 §1.4) for the kit's widgets: every colour keeps its alpha (the
    /// panel is translucent, unlike the dialogs' opaque cards), cards are rounded by 6 and
    /// buttons and cells by 4, and every font is the panel's family.
    pub fn panel(theme: &PanelTheme, generation: u64) -> Theme {
        Theme {
            card: theme.popup,
            tile: theme.card,
            text: theme.text,
            text_dim: theme.subtext,
            accent: theme.accent,
            on_accent: theme.on_accent,
            hover: theme.card_hover,
            danger: theme.negative,
            outline: theme.border,
            // The polkit dialog's and the weather card's scrim (03 §1.4).
            scrim: Rgba::rgba(0, 0, 0, 0x59),
            radius: 6,
            font_size: theme.font_size,
            bold: false,
            generation,
            family: FontFamily::Panel,
            active: theme.card_active,
            divider: theme.divider,
            warning: theme.neutral,
            positive: theme.positive,
            shadow: SHADOW,
            control_radius: 4,
        }
    }

    /// The font of `style`.
    pub fn font(&self, style: TextStyle) -> Font {
        let u = self.font_size;
        let (size, bold) = match style {
            TextStyle::Title => (u * 1.4, true),
            TextStyle::Body => (u, self.bold),
            TextStyle::Strong => (u, true),
            TextStyle::Caption => (u * 0.9, self.bold),
            TextStyle::Heading => (u * 0.9, true),
        };
        Font {
            size,
            bold,
            family: self.family,
        }
    }

    /// The height of one line of `style` in logical pixels: the size times 1.25, rounded up,
    /// as the text renderer draws it.
    pub fn line(&self, style: TextStyle) -> i32 {
        (self.font(style).size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
    }

    /// The overlay over a hovered widget, stronger while it is pressed.
    pub fn hover_overlay(&self, pressed: bool) -> Rgba {
        if pressed {
            self.hover.with_alpha(self.hover.a.saturating_add(0x30))
        } else {
            self.hover
        }
    }
}

/// The WCAG relative luminance of `colour` (its alpha ignored), 0 for black to 1 for white.
pub fn luminance(colour: Rgba) -> f64 {
    let linear = |c: u8| {
        let c = f64::from(c) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(colour.r) + 0.7152 * linear(colour.g) + 0.0722 * linear(colour.b)
}

/// The WCAG contrast ratio of two colours, 1 (none) to 21 (black on white).
pub fn contrast(a: Rgba, b: Rgba) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Black or white, whichever contrasts more with `background` (white when they tie).
pub fn on_colour(background: Rgba) -> Rgba {
    let (white, black) = (Rgba::rgb(255, 255, 255), Rgba::rgb(0, 0, 0));
    if contrast(black, background) > contrast(white, background) {
        black
    } else {
        white
    }
}

/// `colour` at `opacity` (0..=1) of its alpha: how disabled widgets are drawn.
pub fn faded(colour: Rgba, opacity: f32) -> Rgba {
    colour.with_alpha((f32::from(colour.a) * opacity.clamp(0.0, 1.0)).round() as u8)
}

// ---- widget state -------------------------------------------------------------------------

/// What the user is doing with a dialog's widgets. A frame is laid out from it, so a frame
/// cached for one state is rebuilt when the state changes (it compares with `==`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WidgetState {
    /// The widget under the pointer.
    pub hover: Option<WidgetId>,
    /// The widget a button went down on; it is clicked when the button comes up over it.
    pub pressed: Option<WidgetId>,
    /// The widget the keyboard acts on.
    pub focused: Option<WidgetId>,
    /// Whether the focus ring is drawn: only once the keyboard has been used, so a dialog
    /// operated with the pointer shows none.
    pub focus_visible: bool,
    /// Scroll offsets of the scroll views, in logical pixels from the top of their content.
    pub scroll: HashMap<WidgetId, i32>,
    /// The selected item of each virtual list or grid, by index: the keyboard moves it without
    /// the items being laid out ([`widgets::grid`], [`nav`]).
    pub selected: HashMap<WidgetId, usize>,
}

impl WidgetState {
    /// The scroll offset of scroll view `id`, as last set (the layout clamps it).
    pub fn scroll_offset(&self, id: WidgetId) -> i32 {
        self.scroll.get(&id).copied().unwrap_or(0)
    }

    /// The selected item of virtual list or grid `id`, as last set (the layout clamps it).
    #[cfg_attr(not(test), allow(dead_code))] // The panel's lists (CMP.*).
    pub fn selected(&self, id: WidgetId) -> Option<usize> {
        self.selected.get(&id).copied()
    }
}

// ---- display list -------------------------------------------------------------------------

/// Horizontal alignment of text in its rectangle (it is always centred vertically).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Align {
    Start,
    Centre,
    End,
}

/// One primitive of a frame. Rectangles are card-local logical pixels; `clip`, when set, is
/// the scroll viewport the primitive is cut to.
#[derive(Clone, Debug, PartialEq)]
pub enum Prim {
    /// A solid, possibly rounded rectangle (`radii`: top-left, top-right, bottom-right,
    /// bottom-left, logical pixels).
    Fill {
        key: PrimKey,
        rect: Rect,
        color: Rgba,
        radii: [f32; 4],
        clip: Option<Rect>,
    },
    /// One line of text, centred vertically in `rect` and ellipsised to its width.
    Text {
        key: PrimKey,
        rect: Rect,
        text: String,
        font: Font,
        color: Rgba,
        align: Align,
        clip: Option<Rect>,
    },
    /// An application or window icon, scaled into the square centred in `rect`. Looked up off
    /// the main thread (02 §5.3): the square stays empty until the icon arrives.
    Icon {
        key: PrimKey,
        rect: Rect,
        source: IconSource,
        clip: Option<Rect>,
    },
    /// A line glyph in `color`, in the square centred in `rect`.
    Glyph {
        key: PrimKey,
        rect: Rect,
        glyph: Glyph,
        color: Rgba,
        clip: Option<Rect>,
    },
    /// A live picture, fitted into `rect` keeping its aspect ratio and rounded with `radii`;
    /// `placeholder` in `color` while there is no picture.
    Thumb {
        key: PrimKey,
        rect: Rect,
        source: ThumbKey,
        radii: [f32; 4],
        placeholder: Glyph,
        color: Rgba,
        clip: Option<Rect>,
    },
    /// A picture of the image store (02 §5): `fit` into `rect`, rounded with `radii`, then cut
    /// to `round` (another rounded rectangle, for a picture larger than its card, whose corners
    /// then replace `radii`) and to `clip`; drawn at `opacity` (255: opaque). Until the picture
    /// is there (unknown, evicted, still uploading) its slot shows `placeholder` as a fill with
    /// the picture's radii, or nothing.
    Image {
        key: PrimKey,
        rect: Rect,
        image: ImageKey,
        fit: Fit,
        radii: [f32; 4],
        round: Option<RoundClip>,
        opacity: u8,
        placeholder: Option<Rgba>,
        clip: Option<Rect>,
    },
    /// Wrapped text (02 §4.2): lines of `rect`'s width, top-aligned in it and aligned in the width
    /// as `align` says, at most `max_lines` of them and no more than `rect` holds, the last one
    /// ellipsised when there is more. Links are drawn in `link_color` and underlined.
    Paragraph {
        key: PrimKey,
        rect: Rect,
        text: Arc<RichText>,
        font: Font,
        color: Rgba,
        link_color: Rgba,
        max_lines: u16,
        align: Align,
        clip: Option<Rect>,
    },
    /// A secret (02 §4.5): `len` dots in a row (at most [`text::MAX_DOTS`], and as many as
    /// `rect` holds), centred vertically and aligned as `align` says, never the text itself.
    Dots {
        key: PrimKey,
        rect: Rect,
        len: u16,
        font: Font,
        color: Rgba,
        align: Align,
        clip: Option<Rect>,
    },
    /// A vector shape (02 §6.1) in `rect`, rasterised on the CPU at the output's scale and drawn
    /// as a texture covering `rect`.
    Shape {
        key: PrimKey,
        rect: Rect,
        shape: Shape,
        clip: Option<Rect>,
    },
    /// The soft shadow of the rounded box `rect` (02 §6.2), drawn by the GPU: the box grown by
    /// `spread` and moved by `offset` (logical pixels), blurred by a Gaussian of standard
    /// deviation `blur` (logical pixels), in `color` where the box covers fully. It reaches 3σ
    /// past its box; `rect` is the card's, and a card drawn after its shadow covers it. With a
    /// `hole` (the card's corner radius, logical) none of it is drawn under the card itself (a
    /// surface's own shadow, so a translucent card does not show its shadow through itself).
    Shadow {
        key: PrimKey,
        rect: Rect,
        radii: [f32; 4],
        blur: f32,
        spread: i32,
        offset: (i32, i32),
        color: Rgba,
        clip: Option<Rect>,
        hole: Option<f32>,
    },
}

impl Prim {
    /// The primitive's identity.
    pub fn key(&self) -> PrimKey {
        match self {
            Prim::Fill { key, .. }
            | Prim::Text { key, .. }
            | Prim::Icon { key, .. }
            | Prim::Glyph { key, .. }
            | Prim::Thumb { key, .. }
            | Prim::Image { key, .. }
            | Prim::Paragraph { key, .. }
            | Prim::Dots { key, .. }
            | Prim::Shape { key, .. }
            | Prim::Shadow { key, .. } => *key,
        }
    }

    /// Where the primitive is drawn, before clipping (a shadow's box: the shadow reaches past it).
    pub fn rect(&self) -> Rect {
        match self {
            Prim::Fill { rect, .. }
            | Prim::Text { rect, .. }
            | Prim::Icon { rect, .. }
            | Prim::Glyph { rect, .. }
            | Prim::Thumb { rect, .. }
            | Prim::Image { rect, .. }
            | Prim::Paragraph { rect, .. }
            | Prim::Dots { rect, .. }
            | Prim::Shape { rect, .. }
            | Prim::Shadow { rect, .. } => *rect,
        }
    }

    /// The viewport the primitive is cut to.
    pub fn clip(&self) -> Option<Rect> {
        match self {
            Prim::Fill { clip, .. }
            | Prim::Text { clip, .. }
            | Prim::Icon { clip, .. }
            | Prim::Glyph { clip, .. }
            | Prim::Thumb { clip, .. }
            | Prim::Image { clip, .. }
            | Prim::Paragraph { clip, .. }
            | Prim::Dots { clip, .. }
            | Prim::Shape { clip, .. }
            | Prim::Shadow { clip, .. } => *clip,
        }
    }
}

/// How a [`Prim::Image`] is drawn (see there): [`Frame::image`]'s options, by default covering
/// its rectangle, square, opaque, with nothing in its place until it is there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageStyle {
    pub fit: Fit,
    pub radii: [f32; 4],
    pub round: Option<RoundClip>,
    pub opacity: u8,
    pub placeholder: Option<Rgba>,
}

impl Default for ImageStyle {
    fn default() -> ImageStyle {
        ImageStyle {
            fit: Fit::Cover,
            radii: [0.0; 4],
            round: None,
            opacity: 255,
            placeholder: None,
        }
    }
}

/// A rectangle the pointer can act on, and the pointer shape over it.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: WidgetId,
    /// Already cut to the scroll viewport the widget is in.
    pub rect: Rect,
    pub cursor: CursorIcon,
    /// How hovering it is timed (the panel's host, 02 §9.3; the dialogs ignore it).
    pub opts: HitOpts,
}

/// How the panel's host times hovering a widget (02 §9.3): the delay before it hears
/// `HoverEnter`, the grace before `HoverLeave` (the pointer may come back meanwhile and it hears
/// neither), and whether it has a tooltip, which is due after the pointer rested on it for
/// [`TOOLTIP_DELAY`]. By default hovering is told at once and there is no tooltip.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HitOpts {
    pub hover_delay: Duration,
    pub leave_grace: Duration,
    pub tooltip: bool,
}

/// How long the pointer rests on a widget before its tooltip is due (02 §7.6).
pub const TOOLTIP_DELAY: Duration = Duration::from_millis(500);

/// The direction a scroll view scrolls or a drag area follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Axis {
    #[default]
    Vertical,
    Horizontal,
}

/// A widget that captures the pointer while a button is held on it (a slider): the panel's host
/// sends it the drag's start, every move wherever the pointer goes, and its end (02 §9.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DragArea {
    pub id: WidgetId,
    /// Already cut to the scroll viewport the widget is in.
    pub rect: Rect,
    pub axis: Axis,
    /// The points it hears are not clamped to it: a resize handle follows the pointer out of
    /// its own few pixels ([`Frame::drag_free`]).
    pub unclamped: bool,
}

/// A widget the keyboard can focus.
#[derive(Clone, Debug, PartialEq)]
pub struct FocusStop {
    pub id: WidgetId,
    /// Where the widget is, as laid out (inside a scroll view: at the view's current offset,
    /// possibly outside its viewport).
    pub rect: Rect,
    /// The scroll view the widget is in.
    pub scroll: Option<WidgetId>,
    /// The group of widgets laid out in rows (a grid of tiles) the widget is in: Left and Right
    /// walk the group in reading order ([`nav`]).
    pub group: Option<WidgetId>,
    /// Whether it takes typed text (a text field): the panel's keyboard gives it every key that
    /// types, bound or not, and keeps the keys that edit text away from navigation (02 §9.7).
    pub text: bool,
}

/// A scroll view of a frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrollArea {
    pub id: WidgetId,
    /// The part of the card the content shows through.
    pub viewport: Rect,
    /// The height of everything in it.
    pub content_height: i32,
    /// The offset the frame was laid out at (clamped to the content), along `axis`.
    pub offset: i32,
    /// Which way it scrolls; a horizontal one (a row of chips) is as wide as `content_width`.
    pub axis: Axis,
    pub content_width: i32,
}

impl ScrollArea {
    /// The largest offset: the content's far end at the viewport's far end.
    pub fn max_offset(&self) -> i32 {
        match self.axis {
            Axis::Vertical => (self.content_height - self.viewport.size.h).max(0),
            Axis::Horizontal => (self.content_width - self.viewport.size.w).max(0),
        }
    }
}

/// A laid-out dialog: what to draw, and what input acts on.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Frame {
    /// The card's size; the card itself is at the origin.
    pub size: Size<i32, Logical>,
    /// What to draw, back to front.
    pub prims: Vec<Prim>,
    /// What the pointer acts on, back to front.
    pub hits: Vec<Hit>,
    /// What the keyboard can focus, in tab order.
    pub stops: Vec<FocusStop>,
    /// The scroll views.
    pub scrolls: Vec<ScrollArea>,
    /// The widgets that capture the pointer while pressed, back to front.
    pub drags: Vec<DragArea>,
    /// The virtual lists and grids: each is one focus stop whose items the keyboard walks by
    /// index ([`nav`]).
    pub virtuals: Vec<widgets::grid::VirtualArea>,
    /// The viewport of the scroll view being laid out, which everything added is cut to.
    clip: Option<Rect>,
    /// The scroll view being laid out.
    scroll: Option<WidgetId>,
    /// The group of widgets being laid out.
    group: Option<WidgetId>,
}

impl Frame {
    /// An empty frame for a card of `size`.
    pub fn new(size: Size<i32, Logical>) -> Frame {
        Frame {
            size,
            ..Frame::default()
        }
    }

    /// The card's rectangle.
    pub fn bounds(&self) -> Rect {
        Rectangle::from_size(self.size)
    }

    /// A solid fill. A transparent one is kept: widgets draw their states that are off in it,
    /// so that they are made of the same elements in every state (see [`widgets`]).
    pub fn fill(&mut self, key: PrimKey, rect: Rect, color: Rgba, radii: [f32; 4]) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Fill {
            key,
            rect,
            color,
            radii,
            clip,
        });
    }

    /// One line of text in `rect`.
    pub fn text(&mut self, key: PrimKey, rect: Rect, text: &str, font: Font, color: Rgba, align: Align) {
        if rect.is_empty() || text.trim().is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Text {
            key,
            rect,
            text: text.to_owned(),
            font,
            color,
            align,
            clip,
        });
    }

    /// An icon in `rect`.
    pub fn icon(&mut self, key: PrimKey, rect: Rect, source: &IconSource) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Icon {
            key,
            rect,
            source: source.clone(),
            clip,
        });
    }

    /// A glyph in `rect`.
    pub fn glyph(&mut self, key: PrimKey, rect: Rect, glyph: Glyph, color: Rgba) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Glyph {
            key,
            rect,
            glyph,
            color,
            clip,
        });
    }

    /// A slot for the live picture `source`.
    pub fn thumb(
        &mut self,
        key: PrimKey,
        rect: Rect,
        source: ThumbKey,
        radii: [f32; 4],
        placeholder: Glyph,
        color: Rgba,
    ) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Thumb {
            key,
            rect,
            source,
            radii,
            placeholder,
            color,
            clip,
        });
    }

    /// The picture `image` in `rect`, drawn as `style` says. A transparent one (`opacity` 0)
    /// keeps its place, like a transparent fill.
    pub fn image(&mut self, key: PrimKey, rect: Rect, image: ImageKey, style: ImageStyle) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        let ImageStyle {
            fit,
            radii,
            round,
            opacity,
            placeholder,
        } = style;
        self.prims.push(Prim::Image {
            key,
            rect,
            image,
            fit,
            radii,
            round,
            opacity,
            placeholder,
            clip,
        });
    }

    /// The paragraph `text` in `rect` (see [`Prim::Paragraph`]); blank text adds nothing. The
    /// text is shared, so a frame laid out again holds the same paragraph without copying it.
    #[allow(clippy::too_many_arguments)]
    pub fn paragraph(
        &mut self,
        key: PrimKey,
        rect: Rect,
        text: &Arc<RichText>,
        font: Font,
        color: Rgba,
        link_color: Rgba,
        max_lines: u16,
        align: Align,
    ) {
        if rect.is_empty() || max_lines == 0 || text.is_blank() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Paragraph {
            key,
            rect,
            text: Arc::clone(text),
            font,
            color,
            link_color,
            max_lines,
            align,
            clip,
        });
    }

    /// `len` dots in `rect` for a secret of `len` characters (see [`Prim::Dots`]); none adds
    /// nothing.
    pub fn dots(&mut self, key: PrimKey, rect: Rect, len: usize, font: Font, color: Rgba, align: Align) {
        if rect.is_empty() || len == 0 {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Dots {
            key,
            rect,
            len: len.min(usize::from(text::MAX_DOTS)) as u16,
            font,
            color,
            align,
            clip,
        });
    }

    /// The shape `shape` in `rect` (see [`Prim::Shape`]). One that draws nothing (an arc swept
    /// over 0°) keeps its place, like a transparent fill, so an animation never adds or removes an
    /// element.
    pub fn shape(&mut self, key: PrimKey, rect: Rect, shape: Shape) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Shape { key, rect, shape, clip });
    }

    /// The shadow of the rounded box `rect` (see [`Prim::Shadow`]), added before the card that
    /// casts it so that the card covers it. A transparent one keeps its place, like a transparent
    /// fill.
    // For cards inside a surface (the components, CMP.*); a surface's own shadow is the host's
    // (`src/panel/host/scene.rs`).
    #[cfg_attr(not(test), allow(dead_code))]
    #[allow(clippy::too_many_arguments)]
    pub fn shadow(
        &mut self,
        key: PrimKey,
        rect: Rect,
        radii: [f32; 4],
        blur: f32,
        spread: i32,
        offset: (i32, i32),
        color: Rgba,
    ) {
        if rect.is_empty() {
            return;
        }
        let clip = self.clip;
        self.prims.push(Prim::Shadow {
            key,
            rect,
            radii,
            blur,
            spread,
            offset,
            color,
            clip,
            hole: None,
        });
    }

    /// Makes `rect` act on widget `id` for the pointer (the part inside the current scroll
    /// viewport; nothing when none of it is).
    pub fn hit(&mut self, id: WidgetId, rect: Rect, cursor: CursorIcon) {
        self.hit_with(id, rect, cursor, HitOpts::default());
    }

    /// [`Frame::hit`] with its hover timed as `opts` says (the panel's host).
    pub fn hit_with(&mut self, id: WidgetId, rect: Rect, cursor: CursorIcon, opts: HitOpts) {
        if let Some(rect) = self.cut(rect) {
            self.hits.push(Hit { id, rect, cursor, opts });
        }
    }

    /// Makes `rect` a drag area of widget `id` following `axis` (the part inside the current
    /// scroll viewport; nothing when none of it is). It is a hit as well, with `cursor`.
    pub fn drag(&mut self, id: WidgetId, rect: Rect, cursor: CursorIcon, axis: Axis) {
        if let Some(rect) = self.cut(rect) {
            self.hits.push(Hit {
                id,
                rect,
                cursor,
                opts: HitOpts::default(),
            });
            self.drags.push(DragArea {
                id,
                rect,
                axis,
                unclamped: false,
            });
        }
    }

    /// An unclamped drag area ([`Frame::drag_free`]) over `rect` for widget `id`, which has its
    /// own hit already (a cell keeps its hover timing): what a press on it starts is a drag.
    pub fn drag_only(&mut self, id: WidgetId, rect: Rect) {
        if let Some(rect) = self.cut(rect) {
            self.drags.push(DragArea {
                id,
                rect,
                axis: Axis::Horizontal,
                unclamped: true,
            });
        }
    }

    /// [`Frame::drag`] whose points are not clamped to `rect` (they are still `rect`-local): a
    /// resize handle, dragged far past its own few pixels.
    pub fn drag_free(&mut self, id: WidgetId, rect: Rect, cursor: CursorIcon) {
        if let Some(rect) = self.cut(rect) {
            self.hits.push(Hit {
                id,
                rect,
                cursor,
                opts: HitOpts::default(),
            });
            self.drags.push(DragArea {
                id,
                rect,
                axis: Axis::default(),
                unclamped: true,
            });
        }
    }

    /// `rect` cut to the current scroll viewport, `None` when nothing of it is left.
    fn cut(&self, rect: Rect) -> Option<Rect> {
        let rect = match self.clip {
            Some(clip) => rect.intersection(clip)?,
            None => rect,
        };
        (!rect.is_empty()).then_some(rect)
    }

    /// Makes widget `id` at `rect` focusable (the next stop in tab order).
    pub fn stop(&mut self, id: WidgetId, rect: Rect) {
        self.push_stop(id, rect, false);
    }

    /// Makes text field `id` at `rect` focusable: a stop that takes typed text.
    pub fn text_stop(&mut self, id: WidgetId, rect: Rect) {
        self.push_stop(id, rect, true);
    }

    fn push_stop(&mut self, id: WidgetId, rect: Rect, text: bool) {
        let (scroll, group) = (self.scroll, self.group);
        self.stops.push(FocusStop {
            id,
            rect,
            scroll,
            group,
            text,
        });
    }

    /// Runs `content` with every focus stop it adds in group `id`: widgets laid out in rows,
    /// such as the tiles of one or more grids, which Left and Right walk in reading order.
    pub(crate) fn grouped(&mut self, id: WidgetId, content: impl FnOnce(&mut Frame)) {
        let saved = self.group.replace(id);
        content(self);
        self.group = saved;
    }

    /// Runs `content` with everything it adds cut to `viewport`, as scroll view `id`.
    pub(crate) fn clipped(&mut self, id: WidgetId, viewport: Rect, content: impl FnOnce(&mut Frame)) {
        let saved = (self.clip, self.scroll);
        let clip = match self.clip {
            Some(outer) => outer.intersection(viewport).unwrap_or_default(),
            None => viewport,
        };
        self.clip = Some(clip);
        self.scroll = Some(id);
        content(self);
        (self.clip, self.scroll) = saved;
    }

    /// The front-most hit rectangle containing `point`.
    pub fn hit_at(&self, point: Point<f64, Logical>) -> Option<&Hit> {
        self.hits.iter().rev().find(|hit| hit.rect.to_f64().contains(point))
    }

    /// The focus stop of widget `id`.
    pub fn stop_of(&self, id: WidgetId) -> Option<&FocusStop> {
        self.stops.iter().find(|stop| stop.id == id)
    }

    /// Virtual list or grid `id`.
    pub fn virtual_area(&self, id: WidgetId) -> Option<&widgets::grid::VirtualArea> {
        self.virtuals.iter().find(|area| area.id == id)
    }

    /// Scroll view `id`.
    pub fn scroll_area(&self, id: WidgetId) -> Option<&ScrollArea> {
        self.scrolls.iter().find(|area| area.id == id)
    }

    /// The innermost scroll view whose viewport contains `point`.
    pub fn scroll_area_at(&self, point: Point<f64, Logical>) -> Option<&ScrollArea> {
        self.scrolls
            .iter()
            .rev()
            .find(|area| area.viewport.to_f64().contains(point))
    }

    /// The front-most drag area containing `point`.
    pub fn drag_at(&self, point: Point<f64, Logical>) -> Option<&DragArea> {
        self.drags.iter().rev().find(|area| area.rect.to_f64().contains(point))
    }
}

// ---- layout helpers -----------------------------------------------------------------------

/// The rectangle at (`x`, `y`) of `w` x `h`.
pub fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rectangle::new((x, y).into(), (w, h).into())
}

/// `r` shrunk by `by` on every side (never below an empty rectangle at its centre).
pub fn inset(r: Rect, by: i32) -> Rect {
    let w = (r.size.w - 2 * by).max(0);
    let h = (r.size.h - 2 * by).max(0);
    Rectangle::new(
        (r.loc.x + (r.size.w - w) / 2, r.loc.y + (r.size.h - h) / 2).into(),
        (w, h).into(),
    )
}

/// `r` grown by `by` on every side.
pub fn grow(r: Rect, by: i32) -> Rect {
    Rectangle::new(
        (r.loc.x - by, r.loc.y - by).into(),
        (r.size.w + 2 * by, r.size.h + 2 * by).into(),
    )
}

/// A rectangle of `size` centred in `outer` (rounded towards its top-left corner).
pub fn centred(outer: Rect, size: Size<i32, Logical>) -> Rect {
    Rectangle::new(
        (
            outer.loc.x + (outer.size.w - size.w) / 2,
            outer.loc.y + (outer.size.h - size.h) / 2,
        )
            .into(),
        size,
    )
}

/// How many cells `cell` wide fit in `width` with `gap` between them (at least one).
pub fn columns(width: i32, cell: i32, gap: i32) -> i32 {
    ((width + gap) / (cell + gap).max(1)).max(1)
}

/// `count` cells of `cell`, left to right and top to bottom from `origin`, `columns` to a row
/// and `gap` apart both ways.
pub fn grid(origin: Point<i32, Logical>, cell: Size<i32, Logical>, gap: i32, columns: i32, count: usize) -> Vec<Rect> {
    let columns = columns.max(1) as usize;
    (0..count)
        .map(|index| {
            let (column, row) = ((index % columns) as i32, (index / columns) as i32);
            Rectangle::new(
                (origin.x + column * (cell.w + gap), origin.y + row * (cell.h + gap)).into(),
                cell,
            )
        })
        .collect()
}

/// The height of `rows` rows of `cell_height` with `gap` between them.
pub fn grid_height(rows: i32, cell_height: i32, gap: i32) -> i32 {
    if rows <= 0 {
        0
    } else {
        rows * cell_height + (rows - 1) * gap
    }
}

/// Rectangles of `widths` side by side at the end of `row`, `gap` apart, as tall as `row`, in
/// the order given (the last one against the row's end).
pub fn row_end(row: Rect, widths: &[i32], gap: i32) -> Vec<Rect> {
    let total: i32 = widths.iter().sum::<i32>() + gap * (widths.len() as i32 - 1).max(0);
    let mut x = row.loc.x + row.size.w - total;
    widths
        .iter()
        .map(|w| {
            let r = rect(x, row.loc.y, *w, row.size.h);
            x += w + gap;
            r
        })
        .collect()
}

/// A top-to-bottom cursor over a column: each [`Column::take`] returns the next rectangle of
/// the column's width.
#[derive(Clone, Copy, Debug)]
pub struct Column {
    x: i32,
    y: i32,
    w: i32,
}

impl Column {
    /// A column `w` wide whose first rectangle starts at (`x`, `y`).
    pub fn new(x: i32, y: i32, w: i32) -> Column {
        Column { x, y, w }
    }

    /// The next `h` pixels of the column.
    pub fn take(&mut self, h: i32) -> Rect {
        let r = rect(self.x, self.y, self.w, h.max(0));
        self.y += h.max(0);
        r
    }

    /// Leaves `h` pixels empty.
    pub fn skip(&mut self, h: i32) {
        self.y += h;
    }

    /// Where the next rectangle starts.
    pub fn y(&self) -> i32 {
        self.y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widget_ids_are_stable_and_distinct() {
        // FNV-1a test vectors.
        assert_eq!(widget_id(""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(widget_id("a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(widget_id("foobar"), 0x8594_4171_f739_67e8);
        const SHARE: WidgetId = widget_id("button/share");
        assert_eq!(SHARE, widget_id("button/share"));
        assert_ne!(widget_id("tile/output/DP-1"), widget_id("tile/output/DP-2"));
    }

    #[test]
    fn default_theme_follows_the_decorations() {
        let theme = Theme::new(&DecorationsConfig::default(), 7);
        // Breeze Dark (contract A4).
        assert_eq!(theme.card, Rgba::rgb(0x29, 0x2c, 0x30));
        assert_eq!(theme.tile, Rgba::rgb(0x20, 0x23, 0x26));
        assert_eq!(theme.text, Rgba::rgb(0xfc, 0xfc, 0xfc));
        assert_eq!(theme.accent, Rgba::rgb(0x3d, 0xae, 0xe9));
        assert_eq!(theme.danger, Rgba::rgb(0xda, 0x44, 0x53));
        assert_eq!(theme.hover, Rgba::rgba(0xff, 0xff, 0xff, 0x28));
        assert_eq!(theme.hover_overlay(true).a, 0x58);
        assert_eq!(theme.radius, 6);
        assert_eq!(theme.generation, 7);
        // 13 px: body lines of 17 px (13 * 1.25 rounded up), titles 1.4u bold.
        assert_eq!(theme.line(TextStyle::Body), 17);
        assert_eq!(
            theme.font(TextStyle::Title),
            Font {
                size: 13.0 * 1.4,
                bold: true,
                family: FontFamily::Ui,
            }
        );
        assert_eq!(theme.line(TextStyle::Title), 23);
        assert_eq!(theme.line(TextStyle::Caption), 15);
        assert!(!theme.font(TextStyle::Body).bold && theme.font(TextStyle::Heading).bold);
        // The panel's tokens, derived so the dialogs keep their look (02 §3.2).
        assert_eq!(theme.family, FontFamily::Ui);
        assert_eq!(theme.active, Rgba::rgba(0x3d, 0xae, 0xe9, 0x40));
        assert_eq!(theme.divider, theme.outline);
        assert_eq!(theme.warning, Rgba::rgb(0xf6, 0x74, 0x00));
        assert_eq!(theme.positive, Rgba::rgb(0x27, 0xae, 0x60));
        assert_eq!(theme.shadow, Rgba::rgba(0, 0, 0, 0x66));
        assert_eq!(theme.control_radius, theme.radius);
        let panel = Theme {
            family: FontFamily::Panel,
            ..theme.clone()
        };
        assert_eq!(panel.font(TextStyle::Caption).family, FontFamily::Panel);

        // Translucent backgrounds become opaque; the radius stays in 6..=16.
        let config = DecorationsConfig {
            active_background: Rgba::rgba(10, 20, 30, 40),
            corner_radius: 0,
            ..DecorationsConfig::default()
        };
        let theme = Theme::new(&config, 1);
        assert_eq!(theme.card, Rgba::rgb(10, 20, 30));
        assert_eq!(theme.radius, 6);
        let round = DecorationsConfig {
            corner_radius: 64,
            ..DecorationsConfig::default()
        };
        assert_eq!(Theme::new(&round, 1).radius, 16);

        // The accent is `accent`, opaque; `active_border` is only the focused window's border.
        let accented = DecorationsConfig {
            accent: Rgba::rgba(0x11, 0x22, 0x33, 0x44),
            active_border: Rgba::rgb(0xff, 0x00, 0x00),
            ..DecorationsConfig::default()
        };
        assert_eq!(Theme::new(&accented, 1).accent, Rgba::rgb(0x11, 0x22, 0x33));
        assert_eq!(Theme::new(&accented, 1).on_accent, Rgba::rgb(255, 255, 255));
    }

    #[test]
    fn contrast_follows_wcag() {
        let (white, black) = (Rgba::rgb(255, 255, 255), Rgba::rgb(0, 0, 0));
        assert!((luminance(white) - 1.0).abs() < 1e-9);
        assert_eq!(luminance(black), 0.0);
        assert!((contrast(white, black) - 21.0).abs() < 1e-9);
        assert_eq!(contrast(white, black), contrast(black, white));
        assert!((contrast(white, white) - 1.0).abs() < 1e-9);
        // The WCAG example: #777 on white is just below 4.5:1.
        let grey = Rgba::rgb(0x77, 0x77, 0x77);
        assert!((contrast(grey, white) - 4.48).abs() < 0.01, "{}", contrast(grey, white));

        // Text on the accent is white on a dark blue, black on a light accent (Breeze's blue
        // included).
        assert_eq!(on_colour(Rgba::rgb(0x4c, 0x5a, 0x78)), white);
        assert_eq!(on_colour(Rgba::rgb(0xe0, 0xe0, 0xa0)), black);
        assert_eq!(on_colour(Rgba::rgb(0xff, 0xcc, 0x00)), black);
        assert_eq!(Theme::new(&DecorationsConfig::default(), 1).on_accent, black);
        let dark = DecorationsConfig {
            accent: Rgba::rgb(0x4c, 0x5a, 0x78),
            ..DecorationsConfig::default()
        };
        assert_eq!(Theme::new(&dark, 1).on_accent, white);
        // Whatever the accent, the chosen colour is readable on it (4.5:1 is always reachable
        // with black or white: their contrasts multiply to at least 21).
        for accent in [
            Rgba::rgb(0x4c, 0x5a, 0x78),
            Rgba::rgb(0x77, 0x77, 0x77),
            Rgba::rgb(0xe0, 0x44, 0x3e),
        ] {
            assert!(contrast(on_colour(accent), accent) >= 4.5, "{accent:?}");
        }

        // The default theme's text is readable on the card and on tiles.
        let theme = Theme::new(&DecorationsConfig::default(), 1);
        assert!(contrast(theme.text, theme.card) >= 7.0);
        assert!(contrast(theme.text, theme.tile) >= 7.0);
        assert!(contrast(theme.text_dim, theme.card) >= 3.0);
        assert!(contrast(theme.on_accent, theme.accent) >= 4.5);
    }

    #[test]
    fn fading_scales_alpha() {
        assert_eq!(faded(Rgba::rgb(1, 2, 3), 0.4), Rgba::rgba(1, 2, 3, 102));
        assert_eq!(faded(Rgba::rgba(1, 2, 3, 100), 0.5).a, 50);
        assert_eq!(faded(Rgba::rgb(1, 2, 3), 2.0).a, 255);
    }

    #[test]
    fn layout_helpers() {
        let r = rect(10, 20, 100, 50);
        assert_eq!(inset(r, 5), rect(15, 25, 90, 40));
        assert_eq!(inset(r, 30), rect(40, 45, 40, 0), "never negative, centred");
        assert_eq!(grow(r, 3), rect(7, 17, 106, 56));
        assert_eq!(centred(r, (20, 10).into()), rect(50, 40, 20, 10));

        // Columns: (w + gap) / (cell + gap), at least one.
        assert_eq!(columns(952, 232, 16), 3);
        assert_eq!(columns(1000, 232, 16), 4);
        assert_eq!(columns(100, 232, 16), 1);
        assert_eq!(columns(952, 196, 16), 4);

        let cells = grid((24, 100).into(), (232, 180).into(), 16, 3, 5);
        assert_eq!(cells.len(), 5);
        assert_eq!(cells[0], rect(24, 100, 232, 180));
        assert_eq!(cells[2], rect(24 + 2 * 248, 100, 232, 180));
        assert_eq!(cells[3], rect(24, 296, 232, 180));
        for (i, a) in cells.iter().enumerate() {
            for b in &cells[i + 1..] {
                assert!(!a.overlaps(*b), "{a:?} overlaps {b:?}");
            }
        }
        assert_eq!(grid_height(2, 180, 16), 376);
        assert_eq!(grid_height(0, 180, 16), 0);

        let buttons = row_end(rect(0, 500, 400, 36), &[96, 120], 8);
        assert_eq!(buttons, vec![rect(176, 500, 96, 36), rect(280, 500, 120, 36)]);
        assert!(row_end(rect(0, 0, 10, 10), &[], 8).is_empty());

        let mut column = Column::new(24, 24, 300);
        assert_eq!(column.take(48), rect(24, 24, 300, 48));
        column.skip(8);
        assert_eq!(column.take(17), rect(24, 80, 300, 17));
        assert_eq!(column.y(), 97);
    }

    #[test]
    fn frames_cut_hits_to_scroll_views_and_find_what_is_under_the_pointer() {
        let mut frame = Frame::new((400, 300).into());
        let (a, b, c) = (widget_id("a"), widget_id("b"), widget_id("c"));
        frame.hit(a, rect(0, 0, 400, 300), CursorIcon::Default);
        let view = widget_id("view");
        frame.clipped(view, rect(0, 50, 400, 100), |frame| {
            frame.hit(b, rect(10, 20, 100, 60), CursorIcon::Pointer);
            frame.hit(c, rect(10, 200, 100, 60), CursorIcon::Pointer);
            frame.stop(b, rect(10, 20, 100, 60));
            frame.fill((b, 0), rect(10, 20, 100, 60), Rgba::rgb(1, 1, 1), [0.0; 4]);
        });
        frame.stop(a, rect(0, 0, 10, 10));
        // Only the visible part of b is hit; c is entirely outside the viewport.
        assert_eq!(frame.hits.len(), 2);
        assert_eq!(frame.hits[1].rect, rect(10, 50, 100, 30));
        assert_eq!(frame.hit_at((50.0, 60.0).into()).map(|hit| hit.id), Some(b));
        assert_eq!(
            frame.hit_at((50.0, 30.0).into()).map(|hit| hit.id),
            Some(a),
            "above the viewport"
        );
        assert_eq!(frame.hit_at((500.0, 30.0).into()), None);
        assert_eq!(frame.stops[0].scroll, Some(view));
        assert_eq!(frame.stops[1].scroll, None, "the clip ends with the scroll view");
        assert_eq!(frame.prims[0].clip(), Some(rect(0, 50, 400, 100)));
        // Empty fills are not drawn at all; transparent ones keep their place.
        frame.fill((a, 1), rect(0, 0, 0, 10), Rgba::rgb(1, 1, 1), [0.0; 4]);
        assert_eq!(frame.prims.len(), 1);
        frame.fill((a, 2), rect(0, 0, 10, 10), Rgba::rgba(1, 1, 1, 0), [0.0; 4]);
        assert_eq!(frame.prims.len(), 2);
    }
}
