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
//! screen shows it. With the panel on it holds the panel's wallpaper, bar, toast and popup bands
//! as the display does, painted at the capture's scale, without the pictures of hover previews
//! (02 §11.3); never the secure band, which is an overlay. The pointer (and a drag icon) come
//! first when the pointer is on the output; sessions that do not paint cursors draw the list
//! without the pointer.
//!
//! What the screen shows includes the blur: an output's list is built with the backdrops of its
//! blurred windows and layer surfaces, from a [`BlurContext`] of the capture's own (its scale and
//! its colour state, SDR, are not the display's). The caller runs the context's two phases around
//! the scene: [`CaptureScene::track`] before anything probes it, [`CaptureScene::execute`] once
//! something will be drawn. A window's scene has no backdrops, and neither has a thumbnail's:
//! those of windows are the client's raw pixels (contract §3.5), those of outputs are drawn from
//! the mirrors, which hold this scene.
//!
//! A window's scene is its client area as the client drew it ([`window_scene`]): the window's
//! geometry, which leaves out client-side shadows, with its popups, but without Skarn's titlebar
//! and border and without the rounded corners the display cuts. It is drawn at the scale of the
//! output the window is shown on, or scaled to fit into buffers of another size while the window
//! is resized ([`SourceGeometry::letterboxed`]); what lies outside the geometry (a popup reaching
//! out of the window) is cut off at the buffer's edges, and the rest of the buffer is
//! transparent. An X11 application draws its menus and tooltips as separate override-redirect
//! windows, which the window list never shows; those of the captured window's process that
//! overlap it are drawn over it where they are on screen ([`companions`]), or its menus would
//! never show in a capture. The pointer comes first when it is over the window, except for a
//! minimized window, which is on no output.
//!
//! The all-outputs source's scene is every output's mirror (a texture holding what the output shows,
//! [`super::views`]) where the output is in the global layout, at the all-outputs scale, with
//! opaque black between them ([`all_outputs_scene`]). The pointer comes first; a dragged icon is
//! in the mirrors already.
//!
//! A cursor session's scene is the pointer's image alone, filling the buffer, on transparent
//! ([`cursor_scene`]): the compositor's image pixel for pixel, a client's cursor surface tree at
//! the source's scale.

use std::time::{Duration, Instant};

use smithay::{
    backend::renderer::{
        element::{
            memory::MemoryRenderBufferRenderElement, surface::WaylandSurfaceRenderElement,
            texture::TextureRenderElement, AsRenderElements, Element, Kind,
        },
        Color32F,
    },
    desktop::{Space, Window},
    input::pointer::CursorImageStatus,
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Logical, Physical, Point, Rectangle, Scale, Size},
};
use tracing::warn;

use super::{
    cursor::{PointerImage, PointerSource},
    geometry::SourceGeometry,
    pipeline::PaintElement,
    views::SceneView,
};
use crate::{
    backend::render_elements::{
        capture_pointer_elements, framed_window_elements, output_elements_with, surface_tree_elements, ColorManaged,
        Hidden, OutputContent, SkarnRenderElement, SurfaceDescriptions,
    },
    color::OutputColorState,
    cursor::Cursor,
    decor::Decorations,
    effects::{
        blurred::BlurScene,
        config::BlurConfig,
        context::{BlurContext, Executed, ListSpec, RenderGpu, Tracked},
        view::EffectsMode,
    },
    panel::host::scene::ShellScene,
    render::{VulkanRenderer, VulkanTexture},
    state::DndIcon,
};

/// A capture's element list, front to back.
#[derive(Debug)]
pub(crate) struct CaptureScene {
    /// A surface with an HDR image description is in it: the screenshot tool reports it, and a
    /// still with one cannot double as the display copy (03 SH-7).
    hdr_content: bool,
    /// The pointer's elements (first), then everything else.
    elements: Vec<SkarnRenderElement>,
    /// How many of `elements` are the pointer's.
    pointer_len: usize,
    /// Where the elements below every window begin in `elements` (what an `xray` backdrop blurs);
    /// `elements.len()` when the scene has no backdrops. Captures are not padded, so the index is
    /// the one the list builder gave.
    xray_start: usize,
    /// Views drawn behind the elements: the mirrors of the outputs, for the all-outputs source.
    textures: Vec<TextureRenderElement<VulkanTexture>>,
    /// What shows where no element does.
    clear: Color32F,
}

impl CaptureScene {
    /// The elements to draw, front to back: with the pointer for a session that paints cursors,
    /// else without.
    pub fn elements(&self, paint_cursors: bool) -> Vec<PaintElement<'_>> {
        let elements = if paint_cursors {
            &self.elements[..]
        } else {
            &self.elements[self.pointer_len..]
        };
        let textures = self.textures.iter().map(PaintElement::Texture);
        elements.iter().map(PaintElement::Scene).chain(textures).collect()
    }

    /// The clear colour.
    pub fn clear(&self) -> Color32F {
        self.clear
    }

    /// Whether a surface of the scene has an HDR image description.
    pub fn hdr_content(&self) -> bool {
        self.hdr_content
    }

    /// Phase one of the scene's blur (contract §5.7), CPU only: what changed beneath each of its
    /// backdrops since the last scene `context` tracked. It goes before anything probes the
    /// scene, so that the probes see the backdrops' damage. The list is the whole one, the
    /// pointer's elements included: they are in front of everything, so no backdrop has them
    /// beneath it, and sessions that draw without the pointer share the same backdrops.
    pub fn track(&self, context: &mut BlurContext, now: Instant) -> Tracked {
        context.track(&self.elements, self.xray_start, self.clear, now)
    }

    /// Phase two, GPU: draws the pictures the backdrops of the last [`CaptureScene::track`] need.
    /// It goes once something of the scene will be drawn, and before it is: an idle scene runs
    /// no job. The renderer is in the colour state the scene is drawn in.
    pub fn execute(&self, context: &mut BlurContext, renderer: &mut VulkanRenderer, now: Instant) -> Executed {
        let color = renderer.output_color();
        context.execute(&mut RenderGpu { renderer, color }, &self.elements, self.clear, now)
    }

    /// A scene of `elements` (front to back) without the pointer, over `clear`.
    #[cfg(test)]
    pub fn for_test(elements: Vec<SkarnRenderElement>, clear: Color32F) -> Self {
        CaptureScene {
            hdr_content: false,
            xray_start: elements.len(),
            elements,
            pointer_len: 0,
            textures: Vec::new(),
            clear,
        }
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

/// What an output's scene needs to have the blur: the context that keeps the backdrops' pictures
/// (one per source, so that a session that draws the scene again finds them) and the global
/// `[blur]` the surfaces' looks are laid over.
pub(crate) struct CaptureBlur<'a> {
    pub context: &'a mut BlurContext,
    pub config: &'a BlurConfig,
}

/// The scene of `output`, which sits at `geometry` in the global layout, drawn at `scale`.
/// `hidden` leaves client surfaces out (the screenshot tool's `hide_pid`, contract A36); captures
/// pass `None`. `shell` is the panel's part (`Panel::scene` for a capture), `None` while it has
/// no surface. `blur` puts the backdrops of the blurred surfaces in the list, as the display has
/// them; `None` draws them without blur (a device that cannot, `[blur] enabled = false`).
/// `shield` makes the windows marked "no screen cast" black ([`super::shield`]): every capture
/// a client can get passes it, the screenshot tool does not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn output_scene(
    renderer: &mut VulkanRenderer,
    output: &Output,
    geometry: Rectangle<i32, Logical>,
    space: &Space<Window>,
    decorations: &mut Decorations,
    pointer: &CapturePointer<'_>,
    scale: Scale<f64>,
    hidden: Option<Hidden<'_>>,
    mut shell: Option<&mut ShellScene<'_>>,
    blur: Option<CaptureBlur<'_>>,
    shield: bool,
) -> CaptureScene {
    if let Some(shell) = shell.as_mut() {
        shell.begin(output, renderer, decorations);
    }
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
    // The list's space is the output's mode before its transform, which is the buffer's size: a
    // capture is upright.
    let mode_size = output.current_mode().map(|mode| mode.size).unwrap_or_default();
    let list_size = output.current_transform().invert().transform_size(mode_size);
    let mut blur_scene = blur.map(|blur| {
        let spec = ListSpec {
            scale,
            size: list_size,
            color: sdr,
        };
        BlurScene::new(blur.context, blur.config, spec)
    });
    let none = |_: &WlSurface| false;
    let (elements, clear, content) = output_elements_with(
        output,
        space,
        decorations,
        front,
        renderer,
        &sdr,
        scale,
        hidden.unwrap_or(&none),
        shell,
        None,
        blur_scene.as_mut(),
        None,
        shield,
    );
    CaptureScene {
        hdr_content: content.hdr_content,
        xray_start: content.xray_start.unwrap_or(elements.len()),
        elements,
        pointer_len,
        textures: Vec::new(),
        clear,
    }
}

/// The scene of `window`, whose geometry is `area` in the global layout (for a minimized window,
/// where it returns to), drawn as `geometry` says: at its content scale, letterboxed while the
/// window is resized. The X11 `companions` (windows and where they are in the global layout,
/// front to back, see [`companions`]) go over it, and the pointer in front of everything when it
/// is over the window; `pointer` is `None` for a minimized window.
pub(crate) fn window_scene(
    renderer: &mut VulkanRenderer,
    window: &Window,
    area: Rectangle<i32, Logical>,
    companions: &[(Window, Point<i32, Logical>)],
    geometry: &SourceGeometry,
    pointer: Option<&CapturePointer<'_>>,
) -> CaptureScene {
    let scale = geometry.content_scale();
    // Where the window's top-left corner lands in the buffer.
    let offset = geometry.content_offset();
    let mut elements = Vec::new();
    let mut pointer_len = 0;
    if let Some(pointer) = pointer.filter(|pointer| area.to_f64().contains(pointer.location)) {
        // The global point at the buffer's top-left corner, at the content's scale: the pointer
        // lands where it is over the (fitted) window.
        let origin = area.loc.to_f64() - offset.to_f64().to_logical(scale);
        elements = capture_pointer_elements(
            renderer,
            pointer.cursor,
            pointer.status,
            pointer.location,
            origin,
            scale,
            pointer.now,
        );
        pointer_len = elements.len();
    }
    let mut hdr_content = false;
    for (companion, location) in companions {
        let relative = (*location - companion.geometry().loc - area.loc).to_physical_precise_round(scale);
        elements.extend(window_elements(renderer, companion, offset + relative, scale, &mut hdr_content));
    }
    let location = offset - window.geometry().loc.to_physical_precise_round(scale);
    elements.extend(window_elements(renderer, window, location, scale, &mut hdr_content));
    CaptureScene {
        hdr_content,
        xray_start: elements.len(),
        elements,
        pointer_len,
        textures: Vec::new(),
        clear: Color32F::TRANSPARENT,
    }
}

/// What a capture of a window marked "no screen cast" shows ([`super::shield`]): opaque black,
/// all of the buffer, whatever the window draws. For the captures a client can get of the window
/// itself (a session with it as its source, another panel's preview) and the share dialog's
/// thumbnail of it; the screenshot tool draws [`window_scene`].
pub(crate) fn shielded_window_scene() -> CaptureScene {
    CaptureScene {
        hdr_content: false,
        xray_start: 0,
        elements: Vec::new(),
        pointer_len: 0,
        textures: Vec::new(),
        clear: super::shield::SHIELD,
    }
}

/// The scene of the all-outputs source as `geometry` draws it: each of `mirrors` (the mirror of an output,
/// with the output's area in the global layout) where its output is, at the all-outputs scale,
/// over opaque black, which is what the gaps between outputs and an output without a mirror
/// show. `pointer` goes in front of everything; `None` leaves it out.
pub(crate) fn all_outputs_scene(
    renderer: &mut VulkanRenderer,
    mirrors: &[(Rectangle<i32, Logical>, &SceneView)],
    geometry: &SourceGeometry,
    pointer: Option<&CapturePointer<'_>>,
) -> CaptureScene {
    let elements = match pointer {
        Some(pointer) => capture_pointer_elements(
            renderer,
            pointer.cursor,
            pointer.status,
            pointer.location,
            geometry.origin,
            geometry.scale,
            pointer.now,
        ),
        None => Vec::new(),
    };
    let textures = mirrors
        .iter()
        .map(|(area, mirror)| {
            // The all-outputs tracker scales the logical size by the all-outputs scale, so outputs
            // that touch in the layout touch in the buffer, whatever their own scales.
            let location = (area.loc.to_f64() - geometry.origin).to_physical(geometry.scale);
            mirror.element(location, area.size)
        })
        .collect();
    CaptureScene {
        hdr_content: false,
        pointer_len: elements.len(),
        xray_start: elements.len(),
        elements,
        textures,
        clear: Color32F::BLACK,
    }
}

/// The scene of a cursor session's capture session showing `pointer`: its image with its
/// top-left corner at the buffer's, as large as the buffer, over transparent. The compositor's
/// image is drawn at its own size (the scene is drawn at scale 1), or scaled down to the image's
/// when it was too large, a client surface tree at the source's scale, or the smaller one it was
/// scaled down to ([`PointerImage::scale`]). Both are unconverted sRGB, as a capture wants them.
pub(crate) fn cursor_scene(renderer: &mut VulkanRenderer, pointer: &PointerImage) -> CaptureScene {
    let sdr = OutputColorState::SDR;
    let elements = match &pointer.source {
        PointerSource::Named(frame) => {
            // Scaled down to the image's size when it was too large: all of the frame (the
            // source rectangle defaults to the size drawn, which would crop it instead).
            let size = pointer.image.size;
            let full: Size<i32, Logical> = (frame.width as i32, frame.height as i32).into();
            let (src, scaled) = if size == (full.w, full.h).into() {
                (None, None)
            } else {
                (Some(Rectangle::from_size(full.to_f64())), Some((size.w, size.h).into()))
            };
            let element = MemoryRenderBufferRenderElement::from_buffer(
                renderer,
                (0.0, 0.0),
                &frame.buffer,
                None,
                src,
                scaled,
                Kind::Cursor,
            );
            match element {
                Ok(element) => vec![SkarnRenderElement::Texture(ColorManaged::passthrough(element, &sdr))],
                Err(err) => {
                    warn!("failed to import the pointer image for a cursor capture: {err}");
                    Vec::new()
                }
            }
        }
        PointerSource::Surface {
            surface,
            location,
            scale,
        } => surface_tree_elements(renderer, surface, *location, *scale, Kind::Cursor, &sdr),
    };
    CaptureScene {
        hdr_content: false,
        xray_start: elements.len(),
        elements,
        pointer_len: 0,
        textures: Vec::new(),
        clear: Color32F::TRANSPARENT,
    }
}

/// The scene of `window` with Skarn's decoration, for the screenshot tool's window target with
/// `frame` (the IPC's `decorations`, contract A36): its frame `frame` (global logical, its
/// titlebar and border around the client area) drawn as `geometry` says, the window with its
/// rounded client corners as the display draws them, the X11 `companions` over it and the
/// pointer in front when it is over the frame. The window must be in `space` (a shown window);
/// outside the frame's rounded corners the buffer stays transparent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn framed_window_scene(
    renderer: &mut VulkanRenderer,
    window: &Window,
    frame: Rectangle<i32, Logical>,
    space: &Space<Window>,
    decorations: &mut Decorations,
    companions: &[(Window, Point<i32, Logical>)],
    geometry: &SourceGeometry,
    pointer: Option<&CapturePointer<'_>>,
) -> CaptureScene {
    let scale = geometry.content_scale();
    let sdr = OutputColorState::SDR;
    let mut elements = Vec::new();
    let mut pointer_len = 0;
    if let Some(pointer) = pointer.filter(|pointer| frame.to_f64().contains(pointer.location)) {
        elements = capture_pointer_elements(
            renderer,
            pointer.cursor,
            pointer.status,
            pointer.location,
            frame.loc.to_f64(),
            scale,
            pointer.now,
        );
        pointer_len = elements.len();
    }
    let mut hdr_content = false;
    for (companion, location) in companions {
        let relative = (*location - companion.geometry().loc - frame.loc).to_physical_precise_round(scale);
        elements.extend(window_elements(renderer, companion, relative, scale, &mut hdr_content));
    }
    // The frame is an output of its own here: the display's list for one window, relative to it.
    let mut content = OutputContent::default();
    elements.extend(framed_window_elements(
        window,
        space,
        decorations,
        frame,
        renderer,
        scale,
        &sdr,
        &mut content,
        EffectsMode::Raw,
    ));
    CaptureScene {
        hdr_content: hdr_content || content.hdr_content,
        xray_start: elements.len(),
        elements,
        pointer_len,
        textures: Vec::new(),
        clear: Color32F::TRANSPARENT,
    }
}

/// The elements of `window` (its surfaces and popups) with the top-left corner of its surface at
/// `location`, drawn at `scale`, tagged for an SDR capture. Not clipped to rounded corners: a
/// capture shows the client area as the client drew it.
fn window_elements(
    renderer: &mut VulkanRenderer,
    window: &Window,
    location: Point<i32, Physical>,
    scale: Scale<f64>,
    hdr_content: &mut bool,
) -> Vec<SkarnRenderElement> {
    let mut descriptions = SurfaceDescriptions::default();
    descriptions.add_window(window);
    let elements: Vec<WaylandSurfaceRenderElement<VulkanRenderer>> =
        AsRenderElements::<VulkanRenderer>::render_elements(window, renderer, location, scale, 1.0);
    elements
        .into_iter()
        .map(|element| {
            let source = descriptions.get(element.id());
            *hdr_content |= source.is_hdr();
            SkarnRenderElement::Surface(ColorManaged::new(element, source, &OutputColorState::SDR))
        })
        .collect()
}

/// What decides whether an X11 window is drawn into the capture of another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct X11Placement {
    /// The process behind it (`_NET_WM_PID`), when its client says.
    pub pid: Option<u32>,
    /// An override-redirect window: a menu, a tooltip, a drag icon.
    pub override_redirect: bool,
    /// Where it is in the global layout.
    pub bbox: Rectangle<i32, Logical>,
}

/// Whether `candidate` belongs in the capture of an X11 window of process `pid` whose geometry
/// is `area`: an override-redirect window of the same process that overlaps it. Another managed
/// window of the application (a dialog) is a toplevel of its own, captured on its own.
pub(crate) fn is_companion(candidate: &X11Placement, pid: u32, area: Rectangle<i32, Logical>) -> bool {
    candidate.override_redirect && candidate.pid == Some(pid) && candidate.bbox.overlaps(area)
}

/// The override-redirect windows in `space` drawn over the X11 `window`, whose geometry is `area`
/// in the global layout ([`is_companion`]), front to back, each with its location. Matching by
/// process can take in the menu of another window of the same application where it overlaps
/// this one, and misses the menus of an application that draws them from another process; the
/// X11 protocol has nothing better. None for a Wayland window, whose popups are its own.
pub(crate) fn companions(
    space: &Space<Window>,
    window: &Window,
    area: Rectangle<i32, Logical>,
) -> Vec<(Window, Point<i32, Logical>)> {
    let Some(pid) = window.x11_surface().and_then(|surface| surface.pid()) else {
        return Vec::new();
    };
    space
        .elements()
        .rev()
        .filter(|other| *other != window)
        .filter_map(|other| {
            let surface = other.x11_surface()?;
            let placement = X11Placement {
                pid: surface.pid(),
                override_redirect: surface.is_override_redirect(),
                bbox: space.element_bbox(other)?,
            };
            let location = space.element_location(other)?;
            is_companion(&placement, pid, area).then(|| (other.clone(), location))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A Firefox window of process 4242 at (100, 100), 800 × 600.
    const PID: u32 = 4242;
    fn area() -> Rectangle<i32, Logical> {
        rect(100, 100, 800, 600)
    }

    fn menu(pid: Option<u32>, bbox: Rectangle<i32, Logical>) -> X11Placement {
        X11Placement {
            pid,
            override_redirect: true,
            bbox,
        }
    }

    #[test]
    fn menus_of_the_process_over_the_window_are_companions() {
        // A menu inside the window, and one hanging out of its bottom edge.
        assert!(is_companion(&menu(Some(PID), rect(150, 130, 200, 300)), PID, area()));
        assert!(is_companion(&menu(Some(PID), rect(700, 650, 200, 300)), PID, area()));
    }

    #[test]
    fn other_windows_are_not_companions() {
        // Another process's tooltip over the window.
        assert!(!is_companion(&menu(Some(1), rect(150, 130, 200, 30)), PID, area()));
        // A menu whose client never said which process it is.
        assert!(!is_companion(&menu(None, rect(150, 130, 200, 30)), PID, area()));
        // A dialog of the same application: managed, a toplevel of its own.
        let dialog = X11Placement {
            override_redirect: false,
            ..menu(Some(PID), rect(200, 200, 300, 200))
        };
        assert!(!is_companion(&dialog, PID, area()));
        // A menu of the same process elsewhere (over another of its windows), or only touching
        // the window's edge: nothing of it would show.
        assert!(!is_companion(&menu(Some(PID), rect(2000, 100, 200, 300)), PID, area()));
        assert!(!is_companion(&menu(Some(PID), rect(900, 100, 200, 300)), PID, area()));
    }
}
