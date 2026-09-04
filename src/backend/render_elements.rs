//! Render element types fed to the [`DrmCompositor`](smithay::backend::drm::compositor::DrmCompositor)
//! and the per-output element assembly.
//!
//! The element list handed to `render_frame` is front-to-back. For every output it consists of
//! the compositor pointer (or the client's cursor surface) followed by either the toplevel windows
//! mapped in the [`Space`] (each window's surfaces and popups, then its decoration, see
//! [`crate::decor`]) or, when a window is fullscreen on that output, only that window on an
//! opaque black background. The latter lets the compositor put the client buffer straight onto
//! the primary plane (direct scanout) because nothing else has to be composited.
//!
//! Colour management: every element is wrapped in a [`ColorManaged`] that carries the
//! [`ImageDescription`] of its pixels (the surface's `wp_color_management_v1` description, sRGB
//! SDR without one). Drawing sets that description on the [`VulkanFrame`] so the shader
//! converts into the output's encoding; when the description equals the output's the element
//! is a *passthrough* and keeps its underlying storage, which is what makes it eligible for
//! direct scanout on a plane. Elements that need conversion report no storage and are always
//! composited. The compositor's own pointer image is converted on the CPU beforehand (see
//! [`crate::backend::surface`]) and tagged as already encoded, so it stays correct both on the
//! cursor plane and when composited; a client's `wl_shm` cursor surface is converted the same
//! way and keeps `Kind::Cursor`, and only a client cursor that cannot be converted on the CPU
//! (a dma-buf) loses its `Kind::Cursor` and is composited.

use std::collections::HashMap;

use smithay::{
    backend::renderer::{
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            AsRenderElements, Element, Id, Kind, RenderElement, UnderlyingStorage,
        },
        utils::{CommitCounter, DamageSet, OpaqueRegions},
        Color32F,
    },
    desktop::{layer_map_for_output, utils::with_surfaces_surface_tree, LayerMap, Space, Window},
    input::pointer::{CursorImageStatus, CursorImageSurfaceData},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{compositor::with_states, seat::WaylandFocus},
};
use tracing::warn;

use crate::{
    color::{protocol::ColorManagementState, ImageDescription, OutputColorState},
    cursor::CursorFrame,
    decor::Decorations,
    render::{CornerClip, VulkanError, VulkanFrame, VulkanRenderer},
};

/// Background colour behind the windows when nothing is fullscreen.
pub const CLEAR_COLOR: Color32F = Color32F::new(0.10, 0.10, 0.12, 1.0);

/// Background colour when a fullscreen window is shown. Opaque black is one of the two clear
/// colours `DrmCompositor` accepts for primary-plane direct scanout of the topmost element.
pub const CLEAR_COLOR_FULLSCREEN: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

/// A render element tagged with the image description of its pixels.
///
/// See the module documentation for how the tag drives conversion and scanout eligibility.
#[derive(Debug)]
pub struct ColorManaged<E> {
    inner: E,
    source: ImageDescription,
    passthrough: bool,
    kind: Kind,
    /// The rounded rectangle the element is clipped to (window and titlebar corners).
    corner: Option<CornerClip>,
}

impl<E: Element> ColorManaged<E> {
    /// Wraps `inner`, whose pixels are encoded as `source`, for an output in state `output`.
    pub fn new(inner: E, source: ImageDescription, output: &OutputColorState) -> Self {
        let passthrough = output.is_passthrough(&source);
        // A cursor that needs the shader cannot go on the cursor plane (its pixels are copied
        // there verbatim), so it is composited like any other element.
        let kind = match inner.kind() {
            Kind::Cursor if !passthrough => Kind::Unspecified,
            kind => kind,
        };
        ColorManaged {
            inner,
            source,
            passthrough,
            kind,
            corner: None,
        }
    }

    /// Clips the element to a rounded rectangle. A clipped element cannot be scanned out
    /// directly (its corners have to be cut away by the shader) and is no longer fully
    /// opaque in its corner squares.
    pub fn with_corner(mut self, corner: Option<CornerClip>) -> Self {
        let corner = corner.filter(CornerClip::rounds);
        if corner.is_some() {
            // Same reason as a non-passthrough cursor: the cursor plane copies pixels
            // verbatim and cannot round them.
            if self.kind == Kind::Cursor {
                self.kind = Kind::Unspecified;
            }
        }
        self.corner = corner;
        self
    }

    /// Wraps `inner`, whose pixels are already in the output's encoding.
    pub fn passthrough(inner: E, output: &OutputColorState) -> Self {
        Self::new(inner, output.description, output)
    }

    /// The image description of the pixels.
    pub fn source(&self) -> ImageDescription {
        self.source
    }

    /// Whether the pixels are shown without conversion (and may be scanned out directly).
    pub fn is_passthrough(&self) -> bool {
        self.passthrough
    }
}

impl<E: Element> Element for ColorManaged<E> {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let regions = self.inner.opaque_regions(scale);
        let Some(corner) = self.corner else {
            return regions;
        };
        // Opaque regions are relative to the element's location; the clip is absolute.
        let origin = self.inner.geometry(scale).loc;
        let squares = corner
            .corner_squares()
            .into_iter()
            .filter(|square| !square.is_empty())
            .map(|square| Rectangle::new(square.loc - origin, square.size));
        OpaqueRegions::from_slice(&Rectangle::subtract_rects_many(regions, squares))
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        self.kind
    }
}

impl<E: RenderElement<VulkanRenderer>> RenderElement<VulkanRenderer> for ColorManaged<E> {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
    ) -> Result<(), VulkanError> {
        frame.set_source_color(self.source);
        frame.set_corner_clip(self.corner);
        let result = self.inner.draw(frame, src, dst, damage, opaque_regions);
        // Leave the frame in the default state for anything drawn without a wrapper.
        if self.source != ImageDescription::SDR_SRGB {
            frame.set_source_color(ImageDescription::SDR_SRGB);
        }
        frame.set_corner_clip(None);
        result
    }

    fn underlying_storage(&self, renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        if self.passthrough && self.corner.is_none() {
            self.inner.underlying_storage(renderer)
        } else {
            None
        }
    }
}

smithay::backend::renderer::element::render_elements! {
    /// Everything skarn can draw on an output (with the Vulkan renderer).
    pub SkarnRenderElement<=VulkanRenderer>;
    /// A client surface tree: a toplevel window (with its popups), a client cursor surface or
    /// a drag icon.
    Surface = ColorManaged<WaylandSurfaceRenderElement<VulkanRenderer>>,
    /// A texture from CPU memory: the compositor's own pointer image (`Kind::Cursor`, already
    /// in the output's encoding), a title, an icon or a button glyph (sRGB SDR).
    Texture = ColorManaged<MemoryRenderBufferRenderElement<VulkanRenderer>>,
    /// Solid colour fills: titlebars, borders and button highlights (sRGB SDR).
    Solid = ColorManaged<SolidColorRenderElement>,
}

impl std::fmt::Debug for SkarnRenderElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
            Self::Texture(e) => f.debug_tuple("Texture").field(e).finish(),
            Self::Solid(e) => f.debug_tuple("Solid").field(e).finish(),
            Self::_GenericCatcher(_) => f.write_str("_GenericCatcher"),
        }
    }
}

/// The committed image descriptions of the surfaces about to be rendered, keyed by the element
/// id the renderer derives from the surface (`Id::from_wayland_resource`). Surfaces without an
/// explicit description are not stored; [`SurfaceDescriptions::get`] yields sRGB SDR for them.
#[derive(Debug, Default)]
pub struct SurfaceDescriptions {
    map: HashMap<Id, ImageDescription>,
}

impl SurfaceDescriptions {
    /// Records one surface. `states` comes from the tree walk, which already holds the
    /// surface's lock: reading through `surface_description(&WlSurface)` here would re-lock it
    /// and deadlock the compositor.
    fn add(&mut self, surface: &WlSurface, states: &smithay::wayland::compositor::SurfaceData) {
        if let Some(description) = ColorManagementState::surface_description_in(states) {
            self.map.insert(Id::from_wayland_resource(surface), description);
        }
    }

    /// Records the descriptions of `surface` and its subsurfaces.
    pub fn add_surface_tree(&mut self, surface: &WlSurface) {
        with_surfaces_surface_tree(surface, |surface, states| self.add(surface, states));
    }

    /// Records the descriptions of all surfaces of `window` (including its popups).
    pub fn add_window(&mut self, window: &Window) {
        window.with_surfaces(|surface, states| self.add(surface, states));
    }

    /// The description of the surface behind element `id` (sRGB SDR when none was set).
    pub fn get(&self, id: &Id) -> ImageDescription {
        self.map.get(id).copied().unwrap_or(ImageDescription::SDR_SRGB)
    }
}

/// Builds the wrapped elements of a bare surface tree (client cursor, drag icon).
pub fn surface_tree_elements(
    renderer: &mut VulkanRenderer,
    surface: &WlSurface,
    location: Point<i32, Physical>,
    scale: Scale<f64>,
    kind: Kind,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    let mut descriptions = SurfaceDescriptions::default();
    descriptions.add_surface_tree(surface);
    render_elements_from_surface_tree::<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>(
        renderer, surface, location, scale, 1.0, kind,
    )
    .into_iter()
    .map(|element| {
        let source = descriptions.get(element.id());
        SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
    })
    .collect()
}

/// Builds the render elements for the pointer at `location` (output-local logical coordinates).
///
/// A hidden cursor yields nothing; a named cursor is drawn with the compositor's own image
/// (`cursor_buffer`, the pixels of `frame` already converted to the output's encoding, see
/// [`crate::backend::surface::SurfaceData::cursor_buffer`]); a client-provided cursor surface is
/// drawn from `client_cursor` when the backend converted its `wl_shm` buffer to the output's
/// encoding ([`crate::backend::surface::SurfaceData::client_cursor_buffer`]), else rendered as
/// a surface tree. Elements that are in the output's encoding are marked [`Kind::Cursor`] so
/// the DRM compositor may place them on the cursor plane.
#[allow(clippy::too_many_arguments)]
pub fn pointer_elements(
    renderer: &mut VulkanRenderer,
    cursor_status: &CursorImageStatus,
    frame: &CursorFrame,
    cursor_buffer: &MemoryRenderBuffer,
    client_cursor: Option<&MemoryRenderBuffer>,
    location: Point<f64, Logical>,
    scale: Scale<f64>,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    match cursor_status {
        CursorImageStatus::Hidden => Vec::new(),
        CursorImageStatus::Named(_) => {
            // The image was picked for this scale (`Cursor::icon`), so it is drawn 1:1 in
            // physical pixels: the hotspot is in image pixels, and `src`/`size` map the whole
            // texture to its physical size (rounded to whole logical pixels at fractional
            // scales).
            let position = location.to_physical(scale) - frame.hotspot.to_f64().to_physical(Scale::from(1.0));
            let px = Size::<i32, BufferCoords>::from((frame.width as i32, frame.height as i32));
            let logical = Size::<i32, Logical>::from((
                (frame.width as f64 / scale.x).round().max(1.0) as i32,
                (frame.height as f64 / scale.y).round().max(1.0) as i32,
            ));
            encoded_cursor_element(renderer, cursor_buffer, position.to_i32_round(), Some((px, logical)), output_color)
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
            match client_cursor {
                Some(converted) => encoded_cursor_element(renderer, converted, position, None, output_color),
                None => surface_tree_elements(renderer, surface, position, scale, Kind::Cursor, output_color),
            }
        }
    }
}

/// A [`Kind::Cursor`] element for a memory buffer already in the output's encoding.
/// `mapping` = (texture size in pixels, logical size to draw it at) for buffers whose own
/// scale is not the output's; `None` draws the buffer at its own scale.
fn encoded_cursor_element(
    renderer: &mut VulkanRenderer,
    buffer: &MemoryRenderBuffer,
    position: Point<i32, Physical>,
    mapping: Option<(Size<i32, BufferCoords>, Size<i32, Logical>)>,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    let (src, size) = match mapping {
        Some((px, logical)) => (Some(Rectangle::from_size(px.to_f64().to_logical(1.0, Transform::Normal))), Some(logical)),
        None => (None, None),
    };
    match MemoryRenderBufferRenderElement::from_buffer(renderer, position.to_f64(), buffer, None, src, size, Kind::Cursor) {
        Ok(element) => vec![SkarnRenderElement::Texture(ColorManaged::passthrough(element, output_color))],
        Err(err) => {
            warn!("failed to import the pointer image: {err}");
            Vec::new()
        }
    }
}

/// What the window elements of a frame contain, for the HDR and VRR mode decisions.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OutputContent {
    /// A window surface with an HDR image description is visible.
    pub hdr_content: bool,
    /// A window is fullscreen on the output (drives `vrr = "auto"`).
    pub fullscreen_window: bool,
    /// The image description of the fullscreen window's toplevel surface, if a window is
    /// fullscreen and its client set one.
    pub fullscreen: Option<ImageDescription>,
}

/// The elements of the layer surfaces of `map` that are on one of `layers`, front to back.
///
/// `layers` is a set rather than one layer so that the caller keeps the stacking order the map
/// gives (overlay above top, and within a layer the most recently mapped in front).
fn layer_elements(
    map: &LayerMap,
    layers: &[smithay::wayland::shell::wlr_layer::Layer],
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
) -> Vec<SkarnRenderElement> {
    let mut elements = Vec::new();
    for surface in map.layers().rev().filter(|surface| layers.contains(&surface.layer())) {
        let Some(geometry) = map.layer_geometry(surface) else {
            continue;
        };
        let mut descriptions = SurfaceDescriptions::default();
        surface.with_surfaces(|surface, states| descriptions.add(surface, states));
        let surface_elements: Vec<WaylandSurfaceRenderElement<VulkanRenderer>> =
            AsRenderElements::<VulkanRenderer>::render_elements(
                surface,
                renderer,
                geometry.loc.to_physical_precise_round(scale),
                scale,
                1.0,
            );
        elements.extend(surface_elements.into_iter().map(|element| {
            let source = descriptions.get(element.id());
            content.hdr_content |= source.is_hdr();
            SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
        }));
    }
    elements
}

/// Assembles the complete element list for `output`, the clear colour to use and a summary of
/// the content.
///
/// `custom` holds the elements that go on top (pointer, drag icon). If a window is fullscreen on
/// the output only that window is rendered (see the module documentation); otherwise every
/// window of the space that overlaps the output is rendered front to back, each followed by
/// its decoration.
pub fn output_elements(
    output: &Output,
    space: &Space<Window>,
    decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>,
    renderer: &mut VulkanRenderer,
    output_color: &OutputColorState,
) -> (Vec<SkarnRenderElement>, Color32F, OutputContent) {
    let mut content = OutputContent::default();
    let mut elements = custom;

    if let Some(window) = crate::shell::fullscreen_window(output) {
        content.fullscreen_window = true;
        let scale = Scale::from(output.current_scale().fractional_scale());
        // A fullscreen window covers the panels and the wallpaper, but never the overlay
        // layer: a notification or a lock screen has to stay visible. With nothing on that
        // layer the list holds only the window, which is what lets it go straight to a plane.
        elements.extend(layer_elements(
            &layer_map_for_output(output),
            &crate::layer::ABOVE[..1],
            renderer,
            scale,
            output_color,
            &mut content,
        ));
        let mut descriptions = SurfaceDescriptions::default();
        descriptions.add_window(&window);
        content.fullscreen = window
            .wl_surface()
            .and_then(|surface| ColorManagementState::surface_description(&surface));
        let window_elements: Vec<WaylandSurfaceRenderElement<VulkanRenderer>> =
            AsRenderElements::<VulkanRenderer>::render_elements(&window, renderer, (0, 0).into(), scale, 1.0);
        elements.extend(window_elements.into_iter().map(|element| {
            let source = descriptions.get(element.id());
            content.hdr_content |= source.is_hdr();
            SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
        }));
        return (elements, CLEAR_COLOR_FULLSCREEN, content);
    }

    let Some(output_geometry) = space.output_geometry(output) else {
        warn!(output = output.name(), "cannot render: the output is not mapped in the space");
        return (elements, CLEAR_COLOR, content);
    };
    let scale = Scale::from(output.current_scale().fractional_scale());
    let map = layer_map_for_output(output);
    elements.extend(layer_elements(&map, &crate::layer::ABOVE, renderer, scale, output_color, &mut content));
    let below = layer_elements(&map, &crate::layer::BELOW, renderer, scale, output_color, &mut content);
    drop(map);

    // All windows overlapping the output by geometry, not only those the space already
    // attributes to it: a window that just moved here must be drawn before the next
    // `Space::refresh`. Front to back, like `Space::render_elements_for_output`.
    for window in space.elements().rev() {
        let (Some(bbox), Some(location)) = (space.element_bbox(window), space.element_location(window)) else {
            continue;
        };
        let frame = decoration_frame(decorations, space, window);
        let overlaps = output_geometry.overlaps(bbox)
            || frame
                .as_ref()
                .map(|(rect, _)| output_geometry.overlaps(*rect))
                .unwrap_or(false);
        if !overlaps {
            continue;
        }
        let mut descriptions = SurfaceDescriptions::default();
        descriptions.add_window(window);
        let render_location = location - window.geometry().loc - output_geometry.loc;
        // The client area's bottom corners are rounded to match the frame. Only elements that
        // lie inside the client rectangle are clipped: a popup or a subsurface reaching out of
        // the window must not be cut off by it.
        let client_clip = frame.as_ref().and_then(|(rect, layout)| {
            let client = crate::decor::physical_rect(rect.loc - output_geometry.loc, layout.client, scale);
            let radii = layout.client_radii().map(|radius| radius * scale.x as f32);
            Some(CornerClip { rect: client, radii }).filter(CornerClip::rounds)
        });
        let window_elements: Vec<WaylandSurfaceRenderElement<VulkanRenderer>> = AsRenderElements::<VulkanRenderer>::render_elements(
            window,
            renderer,
            render_location.to_physical_precise_round(scale),
            scale,
            1.0,
        );
        elements.extend(window_elements.into_iter().map(|element| {
            let source = descriptions.get(element.id());
            content.hdr_content |= source.is_hdr();
            let corner = client_clip.filter(|clip| {
                let geometry = element.geometry(scale);
                // Surface elements round their location and size separately while the clip
                // rounds both corners, so at fractional scales the two can differ by a
                // pixel; a popup that really sticks out is further out than that.
                let tolerance = Rectangle::new(clip.rect.loc - Point::from((1, 1)), clip.rect.size + Size::from((2, 2)));
                geometry.is_empty() || tolerance.contains_rect(geometry)
            });
            SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color).with_corner(corner))
        }));
        if let Some((rect, layout)) = frame {
            elements.extend(decorations.window_elements(
                renderer,
                window,
                &layout,
                rect.loc,
                output_geometry.loc,
                scale,
                output_color,
            ));
        }
    }
    elements.extend(below);
    (elements, CLEAR_COLOR, content)
}

/// The frame rectangle (global logical) and layout of `window`'s decoration; `None` for
/// fullscreen windows.
fn decoration_frame(
    decorations: &Decorations,
    space: &Space<Window>,
    window: &Window,
) -> Option<(Rectangle<i32, Logical>, crate::decor::FrameLayout)> {
    let layout = crate::decor::frame_layout_for(decorations.config(), window)?;
    let client = space.element_geometry(window)?;
    Some((Rectangle::new(client.loc - layout.client.loc, layout.size), layout))
}
