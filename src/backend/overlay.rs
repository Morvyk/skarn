//! Overlays: what Skarn draws over everything else on an output — its own dialogs and the scrim
//! behind them ([`crate::ui`]), the colour picker's crosshair ([`crate::ui::color_picker`]), the
//! sharing indicator ([`crate::ui::indicator`]), debugging aids.
//!
//! [`overlay_elements`] is the only place they are assembled. `render_frame`
//! ([`crate::backend::surface`]) puts them in front of the whole scene, behind only the pointer
//! and the drag icon, so no client can cover or imitate them: not a fullscreen window, not a
//! surface on the overlay layer. Screen captures and thumbnails build their own element lists
//! (`crate::capture` through [`output_elements_at`](super::render_elements::output_elements_at)),
//! which never contain overlays: a dialog never shows up in the stream it is choosing, and a
//! thumbnail of an output never shows the dialog drawn over it.
//!
//! The panel's secure band (the native lock screen, 02 §7.7, contract A10) is an overlay too, the
//! last of them: behind the dialogs' card and scrim, in front of everything in the scene, so it
//! is never in a capture, and it shows over the lock's colour while the session is locked (the
//! scene's lock branch keeps the overlays).
//!
//! Overlays are sRGB SDR like decorations: every element is wrapped with
//! `ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)`, so an HDR output converts
//! them like any other SDR content.
//!
//! # The thumbnail strip
//!
//! With `SKARN_DEBUG_THUMBNAILS=1` every capture thumbnail ([`crate::capture::views`]) is drawn
//! at the top-left corner of every output, at its own pixel size, in rows as wide as the output,
//! over a dark backdrop that shows where a window's transparent parts are. Each output's own
//! thumbnail in the strip shows that output without the strip: overlays are never in a
//! thumbnail.

use std::sync::OnceLock;

use smithay::{
    backend::renderer::{
        element::{solid::SolidColorRenderElement, Id, Kind},
        utils::CommitCounter,
        Color32F,
    },
    output::Output,
    utils::{Physical, Point, Rectangle, Scale, Size},
};

use super::render_elements::{ColorManaged, SkarnRenderElement};
use crate::{
    capture::{views::debug_thumbnails, CaptureState},
    color::{ImageDescription, OutputColorState},
    decor::Decorations,
    panel::host::{scene::ShellScene, Band},
    render::VulkanRenderer,
    ui::Ui,
};

/// Around and between the thumbnails of the debug strip, in logical pixels.
const STRIP_SPACING: i32 = 8;

/// Behind the thumbnails of the debug strip (premultiplied).
const STRIP_BACKDROP: Color32F = Color32F::new(0.0, 0.0, 0.0, 0.6);

/// What overlays are drawn from. The fields borrow parts of [`Skarn`](crate::state::Skarn)
/// that the rest of a render does not touch, next to the output's surface and renderer.
pub(crate) struct OverlayContext<'a> {
    /// The compositor's dialogs.
    pub ui: &'a mut Ui,
    /// Capture thumbnails, for the dialogs' live previews and the debug strip.
    pub capture: &'a CaptureState,
    /// Fonts, text, icons and glyphs.
    pub decorations: &'a mut Decorations,
}

/// The overlay elements for `output`, front to back, drawn at `scale` for the colour state
/// `output_color`; locations are physical pixels relative to the output's top-left corner.
///
/// The order stays the same from frame to frame (the damage tracker redraws every element whose
/// place in the list changes): the debug strip, then the sharing indicator in the top-right
/// corner (in front of the scrim: sharing goes on while a dialog is up), then the dialog's card
/// on its host output, then what the dialog draws besides it (the colour picker's crosshair on
/// the output under the pointer), then the scrim that dims every output while a dialog is up
/// (not while the colour picker is: the user picks from the screen as it is), then the panel's
/// secure band (`shell`, while the session is locked).
pub(crate) fn overlay_elements(
    ctx: &mut OverlayContext<'_>,
    output: &Output,
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    shell: Option<&mut ShellScene<'_>>,
) -> Vec<SkarnRenderElement> {
    let mut elements = Vec::new();
    if !ctx.ui.is_suspended() {
        elements.extend(ctx.ui.identify.elements(output, renderer, ctx.decorations, scale, output_color));
    }
    // While the session is locked only the sharing indicator: the strip shows the session, and
    // the dialogs are suspended (they draw nothing then).
    if debug_thumbnails() && !ctx.ui.is_suspended() {
        elements.extend(thumbnail_strip(ctx.capture, output, scale, output_color));
    }
    elements.extend(
        ctx.ui
            .indicator
            .output_elements(output, renderer, ctx.decorations, scale, output_color),
    );
    elements.extend(ctx.ui.output_elements(
        output,
        renderer,
        ctx.decorations,
        Some(ctx.capture),
        scale,
        output_color,
    ));
    if let Some(shell) = shell {
        elements.extend(shell.band(Band::Secure, output, renderer, ctx.decorations, scale, output_color, None));
    }
    elements
}

/// The debug strip of every thumbnail (see the module documentation), front to back: the
/// thumbnails, then their backdrop.
fn thumbnail_strip(
    capture: &CaptureState,
    output: &Output,
    scale: Scale<f64>,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    let views: Vec<_> = capture
        .thumbnails()
        .filter_map(|id| capture.thumbnail_view(id))
        .collect();
    let Some(mode) = output.current_mode().filter(|_| !views.is_empty()) else {
        return Vec::new();
    };
    let width = output.current_transform().transform_size(mode.size).w;
    let spacing = (f64::from(STRIP_SPACING) * scale.x).round() as i32;
    let (places, bounds) = strip_layout(views.iter().map(|view| view.size), width, spacing);
    let mut elements = Vec::with_capacity(views.len() + 1);
    for (view, place) in views.iter().zip(places) {
        // At its own pixel size, as far as the output's scale allows.
        let size = view.size.to_f64().to_logical(scale).to_i32_round();
        let element = view.element(place.to_f64(), None, size, 1.0);
        elements.push(SkarnRenderElement::Thumbnail(ColorManaged::new(
            element,
            ImageDescription::SDR_SRGB,
            output_color,
        )));
    }
    // Half the spacing around the thumbnails, so neighbouring rows share their gap.
    let pad = spacing / 2;
    let backdrop = Rectangle::new(
        bounds.loc - Point::from((pad, pad)),
        bounds.size + Size::from((2 * pad, 2 * pad)),
    );
    let backdrop = SolidColorRenderElement::new(
        strip_id(),
        backdrop,
        CommitCounter::default(),
        STRIP_BACKDROP,
        Kind::Unspecified,
    );
    elements.push(SkarnRenderElement::Solid(ColorManaged::new(
        backdrop,
        ImageDescription::SDR_SRGB,
        output_color,
    )));
    elements
}

/// The element id of the strip's backdrop: the same in every frame, so the display redraws it
/// only when the strip changes.
fn strip_id() -> Id {
    static ID: OnceLock<Id> = OnceLock::new();
    ID.get_or_init(Id::new).clone()
}

/// Where images of `sizes` go in a strip at the top-left corner of an output `width` pixels
/// wide, `spacing` pixels apart and from the output's edges: left to right, in rows, a new row
/// when the next image would reach into the right margin (an image wider than the output starts
/// a row of its own). Returns their places and the rectangle they cover.
fn strip_layout(
    sizes: impl IntoIterator<Item = Size<i32, Physical>>,
    width: i32,
    spacing: i32,
) -> (Vec<Point<i32, Physical>>, Rectangle<i32, Physical>) {
    let mut places = Vec::new();
    let (mut x, mut y, mut row_height, mut right) = (spacing, spacing, 0, spacing);
    for size in sizes {
        if x > spacing && x + size.w > width - spacing {
            x = spacing;
            y += row_height + spacing;
            row_height = 0;
        }
        places.push(Point::from((x, y)));
        right = right.max(x + size.w);
        row_height = row_height.max(size.h);
        x += size.w + spacing;
    }
    let bounds = Rectangle::new(
        (spacing, spacing).into(),
        (right - spacing, y + row_height - spacing).into(),
    );
    (places, bounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(w: i32, h: i32) -> Size<i32, Physical> {
        (w, h).into()
    }

    #[test]
    fn the_strip_fills_rows_from_the_top_left_corner() {
        // A 1000 pixel wide output, 10 pixels of spacing: three 300 × 200 images need 10 + 3 ×
        // 310 = 940 pixels, a fourth would reach into the right margin.
        let sizes = [
            size(300, 200),
            size(300, 150),
            size(300, 200),
            size(200, 100),
            size(100, 50),
        ];
        let (places, bounds) = strip_layout(sizes, 1000, 10);
        let expected: Vec<Point<i32, Physical>> = vec![
            (10, 10).into(),
            (320, 10).into(),
            (630, 10).into(),
            // The next row starts below the tallest image of the first.
            (10, 220).into(),
            (220, 220).into(),
        ];
        assert_eq!(places, expected);
        assert_eq!(bounds, Rectangle::new((10, 10).into(), (920, 310).into()));
    }

    #[test]
    fn an_image_wider_than_the_output_gets_a_row_of_its_own() {
        let (places, bounds) = strip_layout([size(2000, 100), size(50, 50)], 1000, 10);
        assert_eq!(places, vec![Point::from((10, 10)), Point::from((10, 120))]);
        assert_eq!(bounds, Rectangle::new((10, 10).into(), (2000, 160).into()));
    }

    #[test]
    fn an_empty_strip_covers_nothing() {
        let (places, bounds) = strip_layout([], 1000, 10);
        assert!(places.is_empty());
        assert!(bounds.is_empty());
    }
}
