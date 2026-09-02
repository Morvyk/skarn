//! Render element types fed to the [`DrmCompositor`](smithay::backend::drm::compositor::DrmCompositor)
//! and the per-output element assembly.
//!
//! The element list handed to `render_frame` is front-to-back. For every output it consists of
//! the compositor pointer (or the client's cursor surface) followed by either the toplevel windows
//! mapped in the [`Space`] or, when a window is fullscreen on that output, only that window on an
//! opaque black background. The latter lets the compositor put the client buffer straight onto
//! the primary plane (direct scanout) because nothing else has to be composited.

use smithay::{
    backend::renderer::{
        element::{
            memory::MemoryRenderBufferRenderElement,
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            AsRenderElements, Kind, RenderElement,
        },
        Color32F, ImportAll, ImportMem, Renderer,
    },
    desktop::{
        space::{space_render_elements, SpaceRenderElements},
        Space, Window,
    },
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    output::Output,
    utils::{Logical, Point, Scale},
    wayland::compositor::with_states,
};
use tracing::warn;

use crate::{cursor::CursorFrame, render::VulkanRenderer};

/// Background colour behind the windows when nothing is fullscreen.
pub const CLEAR_COLOR: Color32F = Color32F::new(0.10, 0.10, 0.12, 1.0);

/// Background colour when a fullscreen window is shown. Opaque black is one of the two clear
/// colours `DrmCompositor` accepts for primary-plane direct scanout of the topmost element.
pub const CLEAR_COLOR_FULLSCREEN: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

smithay::backend::renderer::element::render_elements! {
    /// Everything skarn can draw on an output. `E` is the element type of a window
    /// (`WaylandSurfaceRenderElement<R>` for the Vulkan renderer, see [`SkarnRenderElement`]).
    pub OutputRenderElements<R, E> where R: ImportAll + ImportMem;
    /// Toplevel windows (with their popups) mapped in the [`Space`].
    Space = SpaceRenderElements<R, E>,
    /// A bare surface tree: a fullscreen window rendered outside the space, or a client cursor surface.
    Surface = WaylandSurfaceRenderElement<R>,
    /// The compositor's own pointer image (`Kind::Cursor`, eligible for the cursor plane).
    Pointer = MemoryRenderBufferRenderElement<R>,
    /// Solid colour fills (borders and effects in later milestones).
    Solid = SolidColorRenderElement,
}

/// The render element type used with the Vulkan renderer.
pub type SkarnRenderElement = OutputRenderElements<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>;

impl<R, E> std::fmt::Debug for OutputRenderElements<R, E>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: 'static,
    E: RenderElement<R> + std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Space(e) => f.debug_tuple("Space").field(e).finish(),
            Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
            Self::Pointer(e) => f.debug_tuple("Pointer").field(e).finish(),
            Self::Solid(e) => f.debug_tuple("Solid").field(e).finish(),
            Self::_GenericCatcher(_) => f.write_str("_GenericCatcher"),
        }
    }
}

/// Builds the render elements for the pointer at `location` (output-local logical coordinates).
///
/// A hidden cursor yields nothing; a named cursor is drawn with the compositor's own image
/// (`frame`); a client-provided cursor surface is rendered as a surface tree. All elements are
/// marked [`Kind::Cursor`] so the DRM compositor may place them on the cursor plane.
pub fn pointer_elements<R>(
    renderer: &mut R,
    cursor_status: &CursorImageStatus,
    frame: &CursorFrame,
    location: Point<f64, Logical>,
    scale: Scale<f64>,
) -> Vec<OutputRenderElements<R, WaylandSurfaceRenderElement<R>>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    match cursor_status {
        CursorImageStatus::Hidden => Vec::new(),
        CursorImageStatus::Named(_) => {
            let position = (location - frame.hotspot.to_f64())
                .to_physical(scale)
                .to_i32_round::<i32>();
            match MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                position.to_f64(),
                &frame.buffer,
                None,
                None,
                None,
                Kind::Cursor,
            ) {
                Ok(element) => vec![OutputRenderElements::Pointer(element)],
                Err(err) => {
                    warn!("failed to import the pointer image: {err}");
                    Vec::new()
                }
            }
        }
        CursorImageStatus::Surface(surface) => {
            let hotspot = with_states(surface, |states| {
                states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .and_then(|attrs| attrs.lock().ok().map(|attrs| attrs.hotspot))
                    .unwrap_or_default()
            });
            let position = (location - hotspot.to_f64())
                .to_physical(scale)
                .to_i32_round::<i32>();
            render_elements_from_surface_tree(renderer, surface, position, scale, 1.0, Kind::Cursor)
        }
    }
}

/// Assembles the complete element list for `output` and the clear colour to use.
///
/// `custom` holds the elements that go on top (pointer, drag icon). If a window is fullscreen on
/// the output only that window is rendered (see the module documentation).
pub fn output_elements<R>(
    output: &Output,
    space: &Space<Window>,
    custom: Vec<OutputRenderElements<R, WaylandSurfaceRenderElement<R>>>,
    renderer: &mut R,
) -> (Vec<OutputRenderElements<R, WaylandSurfaceRenderElement<R>>>, Color32F)
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + 'static,
{
    if let Some(window) = crate::shell::fullscreen_window(output) {
        let scale = Scale::from(output.current_scale().fractional_scale());
        let window_elements: Vec<WaylandSurfaceRenderElement<R>> =
            AsRenderElements::<R>::render_elements(&window, renderer, (0, 0).into(), scale, 1.0);
        let elements = custom
            .into_iter()
            .chain(window_elements.into_iter().map(OutputRenderElements::Surface))
            .collect();
        return (elements, CLEAR_COLOR_FULLSCREEN);
    }

    let mut elements = custom;
    match space_render_elements::<_, Window, _>(renderer, [space], output, 1.0) {
        Ok(space_elements) => elements.extend(space_elements.into_iter().map(OutputRenderElements::Space)),
        Err(err) => warn!(output = output.name(), "cannot render space: {err:?}"),
    }
    (elements, CLEAR_COLOR)
}
