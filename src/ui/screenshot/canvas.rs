//! What the screenshot editor draws on each output besides its toolbar (03 §7.6), front to
//! back: the text caret, the size label, the handles and the window-snap highlight (a kit
//! [`Frame`] in output-local logical pixels, drawn by the output's own painter); the selection's
//! border and the dim around it ([`Shade`], in physical pixels); then the annotation layer and
//! the frozen picture ([`frozen_picture`]).
//!
//! The border and the dim are placed in physical pixels, not in the kit's whole logical pixels:
//! the selection's edges lie on the export grid, which at a fractional scale falls between
//! logical pixels, and a dim one pixel short of the selection, or one pixel into it, would show.
//! So the dim ends exactly where the selection begins, and the border lies right outside it.
//!
//! Every part keeps its identity while the editor is up and changes its commit only when it
//! moves, so an idle editor redraws nothing.

use smithay::{
    backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
        Color32F, Renderer,
    },
    utils::{Logical, Physical, Point, Rectangle, Size},
};

use super::select::{self, Region};
use crate::{
    backend::render_elements::{ColorManaged, PhysicalTexture, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    decor::Rgba,
    render::VulkanRenderer,
    screenshot::freeze::FrozenView,
    ui::kit::{rect, widget_id, Align, Frame, Rect, TextStyle, Theme, WidgetId},
};

/// The prims' widget ids.
const CARET: WidgetId = widget_id("screenshot/caret");
const LABEL: WidgetId = widget_id("screenshot/label");
const HANDLES: WidgetId = widget_id("screenshot/handles");
const HIGHLIGHT: WidgetId = widget_id("screenshot/highlight");

/// The handles' colours: white in a dark outline, readable on anything.
pub const HANDLE_FILL: Rgba = Rgba::rgba(0xff, 0xff, 0xff, 0xff);
pub const HANDLE_OUTLINE: Rgba = Rgba::rgba(0, 0, 0, 0x99);

/// The border's two lines: white inside, black outside, like the colour picker's crosshair.
pub const BORDER_INNER: Rgba = Rgba::rgba(0xff, 0xff, 0xff, 0xe6);
pub const BORDER_OUTER: Rgba = Rgba::rgba(0, 0, 0, 0x99);

/// The window-snap highlight's width, logical pixels.
pub const HIGHLIGHT_WIDTH: i32 = 2;

/// The size label's padding and its distance from the selection, logical pixels.
const LABEL_PAD: i32 = 6;
const LABEL_GAP: i32 = 4;

/// What one output shows of the editor's model, in the global layout.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Canvas {
    /// The output's area in the global layout.
    pub area: Rectangle<i32, Logical>,
    pub selection: Option<Region>,
    /// Draw the selection's handles (the selection tool).
    pub handles: bool,
    /// The window window snap would select (global).
    pub highlight: Option<Rectangle<i32, Logical>>,
    /// The size label's text (`1202 × 902`), next to the selection.
    pub label: Option<String>,
    /// The caret of the text box being edited (global) and its colour.
    pub caret: Option<(Rectangle<f64, Logical>, Rgba)>,
}

/// The rectangle of `r` (global) on the output at `area`, in its logical pixels, rounded
/// outwards.
fn local(r: Rectangle<f64, Logical>, area: Rectangle<i32, Logical>) -> Rect {
    let x0 = (r.loc.x - f64::from(area.loc.x)).floor() as i32;
    let y0 = (r.loc.y - f64::from(area.loc.y)).floor() as i32;
    let x1 = (r.loc.x + r.size.w - f64::from(area.loc.x)).ceil() as i32;
    let y1 = (r.loc.y + r.size.h - f64::from(area.loc.y)).ceil() as i32;
    rect(x0, y0, x1 - x0, y1 - y0)
}

/// The kit part of `canvas` on its output (parts 1, 2, 3 and 5 of 03 §7.6), in output-local
/// logical pixels, back to front: the highlight, the handles, the size label, the caret. Parts
/// wholly off the output are left out.
pub fn frame(canvas: &Canvas, theme: &Theme) -> Frame {
    let size = canvas.area.size;
    let mut frame = Frame::new(size);
    let bounds = frame.bounds();
    let on = |r: Rect| r.overlaps(bounds);
    if let Some(window) = canvas.highlight {
        let w = rect(
            window.loc.x - canvas.area.loc.x,
            window.loc.y - canvas.area.loc.y,
            window.size.w,
            window.size.h,
        );
        let t = HIGHLIGHT_WIDTH;
        let lines = [
            rect(w.loc.x, w.loc.y, w.size.w, t),
            rect(w.loc.x, w.loc.y + w.size.h - t, w.size.w, t),
            rect(w.loc.x, w.loc.y + t, t, w.size.h - 2 * t),
            rect(w.loc.x + w.size.w - t, w.loc.y + t, t, w.size.h - 2 * t),
        ];
        for (part, line) in (0u8..).zip(lines) {
            if on(line) {
                frame.fill((HIGHLIGHT, part), line, theme.accent, [0.0; 4]);
            }
        }
    }
    if let (Some(selection), true) = (canvas.selection, canvas.handles) {
        let half = select::HANDLE / 2;
        for (index, (_, centre)) in (0u8..).zip(select::handle_centres(selection)) {
            let x = (centre.x - f64::from(canvas.area.loc.x)).round() as i32;
            let y = (centre.y - f64::from(canvas.area.loc.y)).round() as i32;
            let outline = rect(x - half - 1, y - half - 1, select::HANDLE + 2, select::HANDLE + 2);
            if on(outline) {
                frame.fill((HANDLES, 2 * index), outline, HANDLE_OUTLINE, [0.0; 4]);
                let fill = rect(x - half, y - half, select::HANDLE, select::HANDLE);
                frame.fill((HANDLES, 2 * index + 1), fill, HANDLE_FILL, [0.0; 4]);
            }
        }
    }
    if let (Some(selection), Some(text)) = (canvas.selection, &canvas.label) {
        let pill = label_rect(selection, canvas.area, theme, text);
        if on(pill) {
            let radius = pill.size.h as f32 / 2.0;
            frame.fill((LABEL, 0), pill, theme.card.with_alpha(0xe0), [radius; 4]);
            frame.text(
                (LABEL, 1),
                pill,
                text,
                theme.font(TextStyle::Caption),
                theme.text,
                Align::Centre,
            );
        }
    }
    if let Some((caret, colour)) = canvas.caret {
        let r = local(caret, canvas.area);
        let r = rect(r.loc.x, r.loc.y, 1, r.size.h);
        if on(r) {
            frame.fill((CARET, 0), r, colour, [0.0; 4]);
        }
    }
    frame
}

/// Where the size label goes for `selection` on the output at `area`, output-local: above the
/// selection's top-left corner, or just inside it when there is no room above.
pub fn label_rect(selection: Region, area: Rectangle<i32, Logical>, theme: &Theme, text: &str) -> Rect {
    let h = theme.line(TextStyle::Caption) + 4;
    // Digits and the sign are narrow: this is room enough, not a measurement.
    let chars = text.chars().count() as f32;
    let w = (chars * theme.font(TextStyle::Caption).size * 0.62).ceil() as i32 + 2 * LABEL_PAD;
    let sel = local(selection, area);
    let above = sel.loc.y - LABEL_GAP - h;
    let y = if above >= 0 { above } else { sel.loc.y + LABEL_GAP };
    rect(sel.loc.x, y, w, h)
}

/// `selection` (global) on an output at `origin` of `scale`, in its physical pixels, as the
/// display's pixels are: each edge rounded to the nearest pixel boundary.
pub fn physical_selection(selection: Region, origin: Point<i32, Logical>, scale: f64) -> Rectangle<i32, Physical> {
    let px = |v: f64, o: i32| ((v - f64::from(o)) * scale).round() as i32;
    let x0 = px(selection.loc.x, origin.x);
    let y0 = px(selection.loc.y, origin.y);
    let x1 = px(selection.loc.x + selection.size.w, origin.x);
    let y1 = px(selection.loc.y + selection.size.h, origin.y);
    Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into())
}

/// One solid rectangle of the shade, which keeps its identity and changes its commit only when
/// it moves or changes colour.
#[derive(Debug)]
struct Solid {
    id: Id,
    commit: CommitCounter,
    rect: Rectangle<i32, Physical>,
    color: Color32F,
}

impl Solid {
    fn new() -> Solid {
        Solid {
            id: Id::new(),
            commit: CommitCounter::default(),
            rect: Rectangle::default(),
            color: Color32F::TRANSPARENT,
        }
    }

    fn element(&mut self, rect: Rectangle<i32, Physical>, color: Color32F) -> SolidColorRenderElement {
        if rect != self.rect || color != self.color {
            self.rect = rect;
            self.color = color;
            self.commit.increment();
        }
        SolidColorRenderElement::new(self.id.clone(), rect, self.commit, color, Kind::Unspecified)
    }
}

/// The selection's border and the dim around it on one output (parts 4 and 6 of 03 §7.6), in
/// the output's physical pixels.
#[derive(Debug)]
pub struct Shade {
    /// The inner line's four sides, the outer line's four, the dim's four (or the whole output
    /// in the first, without a selection).
    solids: Vec<Solid>,
}

impl Default for Shade {
    fn default() -> Self {
        Shade {
            solids: (0..12).map(|_| Solid::new()).collect(),
        }
    }
}

/// The rectangles of the ring `by` pixels wide around `inner`: top, bottom, left, right.
fn ring(inner: Rectangle<i32, Physical>, by: i32) -> [Rectangle<i32, Physical>; 4] {
    let (x0, y0) = (inner.loc.x, inner.loc.y);
    let (x1, y1) = (x0 + inner.size.w, y0 + inner.size.h);
    let side = |x: i32, y: i32, w: i32, h: i32| Rectangle::new((x, y).into(), (w, h).into());
    [
        side(x0 - by, y0 - by, x1 - x0 + 2 * by, by),
        side(x0 - by, y1, x1 - x0 + 2 * by, by),
        side(x0 - by, y0, by, y1 - y0),
        side(x1, y0, by, y1 - y0),
    ]
}

/// The dim around `selection` on an output of `size` pixels: above, below, left and right of it
/// (cut to the output); the whole output without a selection.
pub fn dim_rects(
    size: Size<i32, Physical>,
    selection: Option<Rectangle<i32, Physical>>,
) -> Vec<Rectangle<i32, Physical>> {
    let whole = Rectangle::from_size(size);
    // A selection on other outputs leaves all of this one outside it.
    let Some(sel) = selection.and_then(|sel| sel.intersection(whole)) else {
        return vec![whole];
    };
    let (x0, y0) = (sel.loc.x, sel.loc.y);
    let (x1, y1) = (x0 + sel.size.w, y0 + sel.size.h);
    let side = |x: i32, y: i32, w: i32, h: i32| Rectangle::new((x, y).into(), (w, h).into());
    vec![
        side(0, 0, size.w, y0),
        side(0, y1, size.w, size.h - y1),
        side(0, y0, x0, y1 - y0),
        side(x1, y0, size.w - x1, y1 - y0),
    ]
}

impl Shade {
    /// The border around `selection` (physical, output-local) and the dim, front to back, on an
    /// output of `size` pixels at `scale`: the lines are a logical pixel wide each.
    pub fn elements(
        &mut self,
        size: Size<i32, Physical>,
        scale: f64,
        selection: Option<Rectangle<i32, Physical>>,
        dim: f32,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        let managed = |element: SolidColorRenderElement| {
            SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color))
        };
        let whole = Rectangle::from_size(size);
        let line = (scale.round() as i32).max(1);
        let mut elements = Vec::with_capacity(12);
        let (lines, rest) = self.solids.split_at_mut(8);
        if let Some(sel) = selection {
            let rings = [(ring(sel, line), BORDER_INNER), (ring(sel, 2 * line), BORDER_OUTER)];
            for ((rects, colour), solids) in rings.into_iter().zip(lines.chunks_mut(4)) {
                for (r, solid) in rects.into_iter().zip(solids) {
                    // The outer ring's sides reach under the inner's; the inner is in front.
                    if let Some(r) = r.intersection(whole) {
                        elements.push(managed(solid.element(r, colour.to_color32f())));
                    }
                }
            }
        }
        let shade = Rgba::rgba(0, 0, 0, (dim.clamp(0.0, 1.0) * 255.0).round() as u8).to_color32f();
        for (r, solid) in dim_rects(size, selection).into_iter().zip(rest) {
            if !r.is_empty() {
                elements.push(managed(solid.element(r, shade)));
            }
        }
        elements
    }
}

/// The frozen picture of `view` on its output (part 8): the display copy drawn 1:1 onto the
/// output's pixels, tagged with the state it was drawn in, opaque.
pub fn frozen_picture(
    view: &FrozenView,
    renderer: &VulkanRenderer,
    output_color: &OutputColorState,
) -> SkarnRenderElement {
    let size = smithay::backend::renderer::Texture::size(&view.texture);
    let rect = Rectangle::from_size((size.w, size.h).into());
    let element = PhysicalTexture::new(view.id.clone(), renderer.context_id(), view.texture.clone(), rect, true);
    SkarnRenderElement::Physical(ColorManaged::new(element, view.description, output_color))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decor::DecorationsConfig, ui::kit::Prim};

    fn theme() -> Theme {
        Theme::new(&DecorationsConfig::default(), 1)
    }

    fn phys(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn the_dim_ends_where_the_selection_begins() {
        let size = Size::from((1000, 800));
        assert_eq!(dim_rects(size, None), [phys(0, 0, 1000, 800)]);
        let sel = phys(100, 200, 300, 400);
        let rects = dim_rects(size, Some(sel));
        assert_eq!(
            rects,
            [
                phys(0, 0, 1000, 200),
                phys(0, 600, 1000, 200),
                phys(0, 200, 100, 400),
                phys(400, 200, 600, 400)
            ]
        );
        // Every pixel of the output is dimmed or selected, and none both.
        let area = |r: &Rectangle<i32, Physical>| r.size.w * r.size.h;
        assert_eq!(rects.iter().map(area).sum::<i32>() + area(&sel), 1000 * 800);
        assert!(rects.iter().all(|r| !r.overlaps(sel)));
        // A selection on another output dims all of this one.
        assert_eq!(dim_rects(size, Some(phys(2000, 0, 10, 10))), [phys(0, 0, 1000, 800)]);
    }

    #[test]
    fn the_selection_lands_on_physical_pixels() {
        // DP-1 at 1.5: the grid's 150..1352 pixels.
        let selection = Rectangle::new(
            (100.0, 100.0).into(),
            (801.333_333_333_333_3, 601.333_333_333_333_3).into(),
        );
        assert_eq!(
            physical_selection(selection, (0, 0).into(), 1.5),
            phys(150, 150, 1202, 902)
        );
        // On an output right of another.
        assert_eq!(
            physical_selection(
                Rectangle::new((1930.0, 10.0).into(), (20.0, 20.0).into()),
                (1920, 0).into(),
                1.0
            ),
            phys(10, 10, 20, 20)
        );
    }

    #[test]
    fn the_canvas_frame_has_its_parts_where_they_belong() {
        let theme = theme();
        let area = Rectangle::new((1920, 0).into(), (1920, 1080).into());
        let canvas = Canvas {
            area,
            selection: Some(Rectangle::new((2020.0, 100.0).into(), (400.0, 300.0).into())),
            handles: true,
            highlight: Some(Rectangle::new((1940, 20).into(), (200, 100).into())),
            label: Some("400 × 300".into()),
            caret: Some((
                Rectangle::new((2100.5, 150.0).into(), (0.0, 24.0).into()),
                Rgba::rgb(0xda, 0x44, 0x53),
            )),
        };
        let frame = frame(&canvas, &theme);
        let fills = |id: WidgetId| {
            frame
                .prims
                .iter()
                .filter(|prim| matches!(prim, Prim::Fill { key, .. } if key.0 == id))
                .count()
        };
        assert_eq!(fills(HIGHLIGHT), 4);
        assert_eq!(fills(HANDLES), 16);
        assert_eq!(fills(LABEL), 1);
        assert_eq!(fills(CARET), 1);
        // The handles in output-local pixels: the top-left one at (100, 100).
        let first = frame
            .prims
            .iter()
            .find(|prim| prim.key() == (HANDLES, 1))
            .unwrap()
            .rect();
        assert_eq!(first, rect(96, 96, 8, 8));
        // The label above the selection, at its left edge; at the top of the output inside it.
        let label = label_rect(canvas.selection.unwrap(), area, &theme, "400 × 300");
        assert!(label.loc.y + label.size.h <= 100 && label.loc.x == 100, "{label:?}");
        let top = Rectangle::new((2020.0, 2.0).into(), (400.0, 300.0).into());
        assert!(label_rect(top, area, &theme, "400 × 300").loc.y > 2);
        // Nothing of it on the output to its left.
        let left = Canvas {
            area: Rectangle::new((0, 0).into(), (1920, 1080).into()),
            ..canvas
        };
        assert!(super::frame(&left, &theme).prims.is_empty());
    }
}
