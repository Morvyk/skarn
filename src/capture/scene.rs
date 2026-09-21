//! What a capture shows: the element lists captures are drawn from.
//!
//! Captures never copy what the display scanned out. The swapchain misses whatever sits on a
//! plane (the pointer, a directly scanned-out fullscreen window), and on an HDR output it holds
//! PQ-encoded pixels. A capture builds its own element list instead, in
//! [`OutputColorState::SDR`], and the renderer draws it in that state: SDR content comes out
//! bit-exact, HDR content through the same clip at reference white the display uses for SDR
//! outputs. Compositor overlays never appear in a capture, because they are not in these lists.
//!
//! An output's scene is its own element list ([`output_elements_at`]) at the output's scale
//! and in its upright orientation, so the buffer holds the output's native resolution as the
//! screen shows it. The pointer (and a drag icon) come first when the pointer is on the output;
//! sessions that do not paint cursors draw the list without the pointer.

use std::time::Duration;

use smithay::{
    backend::renderer::{element::Kind, Color32F},
    desktop::{Space, Window},
    input::pointer::CursorImageStatus,
    output::Output,
    utils::{IsAlive, Logical, Point, Rectangle, Scale},
};

use crate::{
    backend::render_elements::{capture_pointer_elements, output_elements_at, surface_tree_elements, SkarnRenderElement},
    color::OutputColorState,
    cursor::Cursor,
    decor::Decorations,
    render::VulkanRenderer,
    state::DndIcon,
};

/// A capture's element list, front to back.
#[derive(Debug)]
pub(crate) struct CaptureScene {
    /// The pointer's elements (first), then everything else.
    elements: Vec<SkarnRenderElement>,
    /// How many of `elements` are the pointer's.
    pointer_len: usize,
    /// What shows where no element does.
    clear: Color32F,
}

impl CaptureScene {
    /// The elements to draw: with the pointer for a session that paints cursors, else without.
    pub fn elements(&self, paint_cursors: bool) -> &[SkarnRenderElement] {
        if paint_cursors {
            &self.elements
        } else {
            &self.elements[self.pointer_len..]
        }
    }

    /// The clear colour.
    pub fn clear(&self) -> Color32F {
        self.clear
    }
}

/// The pointer as captures draw it.
pub(crate) struct CapturePointer<'a> {
    /// The compositor's cursor images.
    pub cursor: &'a Cursor,
    /// What the pointer shows (a named shape, a client surface, nothing).
    pub status: &'a CursorImageStatus,
    /// Where it is, in the global layout.
    pub location: Point<f64, Logical>,
    /// The icon of a drag in progress.
    pub dnd_icon: Option<&'a DndIcon>,
    /// The clock time, which picks the frame of an animated cursor.
    pub now: Duration,
}

/// The scene of `output`, which sits at `geometry` in the global layout, drawn at `scale`.
pub(crate) fn output_scene(
    renderer: &mut VulkanRenderer,
    output: &Output,
    geometry: Rectangle<i32, Logical>,
    space: &Space<Window>,
    decorations: &mut Decorations,
    pointer: &CapturePointer<'_>,
    scale: Scale<f64>,
) -> CaptureScene {
    let sdr = OutputColorState::SDR;
    let origin = geometry.loc.to_f64();
    let mut front = Vec::new();
    let mut pointer_len = 0;
    if geometry.to_f64().contains(pointer.location) {
        front = capture_pointer_elements(
            renderer,
            pointer.cursor,
            pointer.status,
            pointer.location,
            origin,
            scale,
            pointer.now,
        );
        pointer_len = front.len();
        // Placed as the display places it. A dragged icon is content, not the cursor: it shows
        // whether the session paints cursors or not.
        if let Some(icon) = pointer.dnd_icon.filter(|icon| icon.surface.alive()) {
            let position = (pointer.location - origin + icon.offset.to_f64())
                .to_physical(scale)
                .to_i32_round::<i32>();
            front.extend(surface_tree_elements(renderer, &icon.surface, position, scale, Kind::Unspecified, &sdr));
        }
    }
    let (elements, clear, _) = output_elements_at(output, space, decorations, front, renderer, &sdr, scale);
    CaptureScene {
        elements,
        pointer_len,
        clear,
    }
}
