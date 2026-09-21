//! Overlays: what Skarn draws over everything else on an output — its own dialogs and the scrim
//! behind them ([`crate::ui`]), the sharing indicator, debugging aids.
//!
//! [`overlay_elements`] is the only place they are assembled. `render_frame`
//! ([`crate::backend::surface`]) puts them in front of the whole scene, behind only the pointer
//! and the drag icon, so no client can cover or imitate them: not a fullscreen window, not a
//! surface on the overlay layer. Screen captures and thumbnails build their own element lists
//! (`crate::capture` through [`output_elements_at`](super::render_elements::output_elements_at)),
//! which never contain overlays: a dialog never shows up in the stream it is choosing, and a
//! thumbnail of an output never shows the dialog drawn over it.
//!
//! Overlays are sRGB SDR like decorations: every element is wrapped with
//! `ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)`, so an HDR output converts
//! them like any other SDR content.

use smithay::{output::Output, utils::Scale};

use super::render_elements::SkarnRenderElement;
use crate::{capture::CaptureState, color::OutputColorState, decor::Decorations, render::VulkanRenderer, ui::Ui};

/// What overlays are drawn from. The fields borrow parts of [`Skarn`](crate::state::Skarn)
/// that the rest of a render does not touch, next to the output's surface and renderer.
// Read by the overlays, which do not exist yet.
#[allow(dead_code)]
pub(crate) struct OverlayContext<'a> {
    /// The compositor's dialogs.
    pub ui: &'a mut Ui,
    /// Capture thumbnails, for the dialogs' live previews.
    pub capture: &'a CaptureState,
    /// Fonts, text, icons and glyphs.
    pub decorations: &'a mut Decorations,
}

/// The overlay elements for `output`, front to back, drawn at `scale` for the colour state
/// `output_color`; locations are physical pixels relative to the output's top-left corner.
pub(crate) fn overlay_elements(
    _ctx: &mut OverlayContext<'_>,
    _output: &Output,
    _renderer: &mut VulkanRenderer,
    _scale: Scale<f64>,
    _output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    Vec::new()
}
