//! Render element types fed to the [`DrmCompositor`](smithay::backend::drm::compositor::DrmCompositor)
//! and the per-output element assembly.
//!
//! The element list handed to `render_frame` is front-to-back. For every output it consists of
//! the compositor pointer (or the client's cursor surface), the drag icon and Skarn's own
//! overlays (see [`crate::backend::overlay`]), followed by either the toplevel windows
//! mapped in the [`Space`] (each window's surfaces and popups, then its decoration, see
//! [`crate::decor`]) or, when a window covers that output (it is fullscreen and no other window of
//! its workspace took the focus after it, see [`crate::covering`]), only that window on an
//! opaque black background. The latter lets the compositor put the client buffer straight onto
//! the primary plane (direct scanout) because nothing else has to be composited. Only the
//! fullscreen window's transient children (its dialogs, see [`crate::window`]) are drawn over
//! it, with their decorations: a file chooser opened from a fullscreen video player has to be
//! seen. While one is up, the window is composited like any other. While the session is locked
//! an output shows only its lock surface, over the lock's colour ([`crate::lock`]).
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
//!
//! Screen captures are always 8-bit sRGB, whatever the output shows. They build the same list
//! with [`output_elements_at`], at a scale of their own and in [`OutputColorState::SDR`], and
//! take the pointer from [`capture_pointer_elements`], which draws the unconverted image: the
//! display's converted copy holds PQ-encoded pixels on an HDR output and would come out wrong.
//! The overlays are never part of them: they only exist in the display's `custom` list.
//!
//! [`PhysicalTexture`] draws a texture onto exact physical pixels, whatever the target's scale:
//! the screenshot tool's frozen pictures and export compositions must land on exactly the pixels
//! they were made for, which a logical size cannot always say at fractional scales.
//!
//! [`ShadowElement`] is the drop shadow under a shell surface or a kit card: no texture, drawn
//! analytically by the shadow pipeline at whatever scale the list is built at.

use std::{collections::HashMap, time::Duration};

use smithay::{
    backend::renderer::{
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            solid::SolidColorRenderElement,
            surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
            texture::TextureRenderElement,
            AsRenderElements, Element, Id, Kind, RenderElement, RenderElementPresentationState,
            RenderElementStates, RenderingReason, UnderlyingStorage,
        },
        utils::{CommitCounter, DamageSet, DamageSnapshot, OpaqueRegions},
        Color32F, ContextId, Frame, Texture,
    },
    desktop::{layer_map_for_output, utils::with_surfaces_surface_tree, LayerMap, Space, Window},
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoords, IsAlive, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
    wayland::{compositor::with_states, seat::WaylandFocus},
};
use tracing::warn;

use super::padding::{Mark, PadElement, Slot};
use crate::{
    anim::AnimScene,
    color::{protocol::ColorManagementState, ImageDescription, OutputColorState},
    cursor::{Cursor, CursorFrame},
    decor::Decorations,
    effects::{
        backdrop::BackdropElement,
        blurred::{BlurScene, WindowPlace},
        view::{layer_alpha, window_alpha, window_alpha_with, window_surface_elements, EffectsMode},
    },
    panel::host::{scene::ShellScene, Band},
    render::{CornerClip, ShadowParams, VulkanError, VulkanFrame, VulkanRenderer, VulkanTexture},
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

    /// Whether the element is clipped to rounded corners.
    pub fn has_corner(&self) -> bool {
        self.corner.is_some()
    }

    /// The wrapped element.
    pub fn inner(&self) -> &E {
        &self.inner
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

impl<E: RenderElement<VulkanRenderer>> ColorManaged<E> {
    /// [`RenderElement::draw`] for an element that is drawn `offset` further to the top-left than it
    /// is placed in its list: `dst` and `damage` are already where it lands, and the rounded clip,
    /// which is in the list's coordinates, goes with them (a blurred backdrop's scene is drawn
    /// relative to its region's corner).
    pub fn draw_moved(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        offset: Point<i32, Physical>,
    ) -> Result<(), VulkanError> {
        frame.set_source_color(self.source);
        frame.set_corner_clip(self.corner.map(|clip| CornerClip {
            rect: Rectangle::new(clip.rect.loc - offset, clip.rect.size),
            radii: clip.radii,
        }));
        let result = self.inner.draw(frame, src, dst, damage, opaque_regions, None);
        // Leave the frame in the default state for anything drawn without a wrapper.
        if self.source != ImageDescription::SDR_SRGB {
            frame.set_source_color(ImageDescription::SDR_SRGB);
        }
        frame.set_corner_clip(None);
        result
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
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        frame.set_source_color(self.source);
        frame.set_corner_clip(self.corner);
        let result = self.inner.draw(frame, src, dst, damage, opaque_regions, cache);
        // Leave the frame in the default state for anything drawn without a wrapper.
        if self.source != ImageDescription::SDR_SRGB {
            frame.set_source_color(ImageDescription::SDR_SRGB);
        }
        frame.set_corner_clip(None);
        result
    }

    fn underlying_storage(&self, renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        // A translucent element (a rule's opacity, `wp_alpha_modifier_v1`) is blended by the shader:
        // a plane would show it opaque.
        if self.passthrough && self.corner.is_none() && self.inner.alpha() >= 1.0 {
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
    /// A live thumbnail (capture subsystem texture, sRGB SDR).
    Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>,
    /// A texture on exact physical pixels (the screenshot tool, [`PhysicalTexture`]).
    Physical = ColorManaged<PhysicalTexture>,
    /// The drop shadow of a shell surface or a kit card ([`ShadowElement`], sRGB SDR).
    Shadow = ColorManaged<ShadowElement>,
    /// The blurred picture of what is behind a surface ([`BackdropElement`], the output's linear
    /// working state).
    Backdrop = ColorManaged<BackdropElement>,
    /// A pixel that draws nothing, to keep the damage tracker's z-indices where they were
    /// ([`crate::backend::padding`]).
    Pad = PadElement,
    /// Another element drawn through an animation's map ([`crate::anim`]): a window growing,
    /// fading or sliding, or a ghost of one that left. Never on a plane.
    Animated = crate::anim::AnimatedElement,
}

impl std::fmt::Debug for SkarnRenderElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Surface(e) => f.debug_tuple("Surface").field(e).finish(),
            Self::Texture(e) => f.debug_tuple("Texture").field(e).finish(),
            Self::Solid(e) => f.debug_tuple("Solid").field(e).finish(),
            Self::Thumbnail(e) => f.debug_tuple("Thumbnail").field(e).finish(),
            Self::Physical(e) => f.debug_tuple("Physical").field(e).finish(),
            Self::Shadow(e) => f.debug_tuple("Shadow").field(e).finish(),
            Self::Backdrop(e) => f.debug_tuple("Backdrop").field(e).finish(),
            Self::Pad(e) => f.debug_tuple("Pad").field(e).finish(),
            Self::Animated(e) => f.debug_tuple("Animated").field(e).finish(),
            Self::_GenericCatcher(_) => f.write_str("_GenericCatcher"),
        }
    }
}

/// A texture drawn onto a rectangle of physical pixels, whatever the target's scale. It is 1:1
/// when the rectangle has the texture's size: the screenshot tool's frozen pictures, annotation
/// layers and export compositions, which must land on exactly the pixels they were made for. A
/// [`TextureRenderElement`] gets its size in whole logical pixels, and at 1.5 not every pixel
/// width can be written that way (2560 px are 1706.67 logical pixels).
///
/// No capture scene ever holds one: only the screenshot tool makes them (03 §8.6; the second
/// element variant after `Thumbnail`, and its owner is the screenshot area).
#[derive(Debug)]
pub struct PhysicalTexture {
    presentation: Option<super::hdr::Presentation>,
    id: Id,
    context_id: ContextId<VulkanTexture>,
    texture: VulkanTexture,
    rect: Rectangle<i32, Physical>,
    opaque: bool,
    /// The texture's changes, in texture pixels, mapped into `rect` by its scale factor.
    damage: DamageSnapshot<i32, BufferCoords>,
    /// The part of the texture that is drawn onto `rect`, in texture pixels; `None`: all of it.
    part: Option<Rectangle<f64, BufferCoords>>,
}

impl PhysicalTexture {
    /// `texture` drawn onto `rect`, declared fully opaque with `opaque`. It damages nothing after
    /// the first draw, unless [`PhysicalTexture::with_damage`] says otherwise.
    pub fn new(
        id: Id,
        context_id: ContextId<VulkanTexture>,
        texture: VulkanTexture,
        rect: Rectangle<i32, Physical>,
        opaque: bool,
    ) -> Self {
        PhysicalTexture {
            presentation: None,
            id,
            context_id,
            texture,
            rect,
            opaque,
            damage: DamageSnapshot::empty(),
            part: None,
        }
    }

    /// Only `part` of the texture (texture pixels) is drawn, onto the whole rectangle: a
    /// magnified view of a composed scene ([`crate::zoom`]). A part that reaches outside the
    /// texture is cut to it. The element's damage is the texture's inside the part; whoever
    /// changes the part between two draws says so itself (a new part moves every pixel).
    pub fn with_part(mut self, part: Rectangle<f64, BufferCoords>) -> Self {
        let size = self.texture.size().to_f64();
        let x0 = part.loc.x.clamp(0.0, size.w);
        let y0 = part.loc.y.clamp(0.0, size.h);
        let x1 = (part.loc.x + part.size.w).clamp(x0, size.w);
        let y1 = (part.loc.y + part.size.h).clamp(y0, size.h);
        self.part = (x1 > x0 && y1 > y0).then(|| Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()));
        self
    }

    /// The part of the texture that is drawn: [`PhysicalTexture::with_part`]'s, else all of it.
    fn drawn_part(&self) -> Rectangle<f64, BufferCoords> {
        self.part.unwrap_or_else(|| Rectangle::from_size(self.texture.size().to_f64()))
    }

    /// The texture is an entire composed scene, drawn as the output's final display resolve.
    pub fn with_presentation(mut self, presentation: super::hdr::Presentation) -> Self {
        self.presentation = Some(presentation).filter(|presentation| !presentation.is_identity());
        self
    }

    /// The texture's changes (texture pixels) with the commit that counts them: a texture drawn
    /// into again (a live annotation layer) damages only what changed since a tracker last drew
    /// it.
    #[allow(dead_code)] // The editor's annotation layer (S1.SHOT.7).
    pub fn with_damage(mut self, damage: DamageSnapshot<i32, BufferCoords>) -> Self {
        self.damage = damage;
        self
    }
}

impl Element for PhysicalTexture {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.damage.current_commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.drawn_part()
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.rect
    }

    fn damage_since(&self, _scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        let whole = Rectangle::from_size(self.rect.size);
        let Some(damage) = self.damage.damage_since(commit) else {
            return DamageSet::from_slice(&[whole]);
        };
        let part = self.drawn_part();
        let fx = f64::from(self.rect.size.w) / part.size.w.max(1.0);
        let fy = f64::from(self.rect.size.h) / part.size.h.max(1.0);
        // A magnified texel is interpolated with its neighbours: a change reaches one texel
        // further than itself on the screen.
        let reach = if self.part.is_some() { 1.0 } else { 0.0 };
        damage
            .iter()
            .filter_map(|rect| {
                // Outwards to whole pixels, so a scaled texture never loses the edge of a change.
                let x0 = ((f64::from(rect.loc.x) - reach - part.loc.x) * fx).floor() as i32;
                let y0 = ((f64::from(rect.loc.y) - reach - part.loc.y) * fy).floor() as i32;
                let x1 = ((f64::from(rect.loc.x + rect.size.w) + reach - part.loc.x) * fx).ceil() as i32;
                let y1 = ((f64::from(rect.loc.y + rect.size.h) + reach - part.loc.y) * fy).ceil() as i32;
                Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()).intersection(whole)
            })
            .collect()
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        if self.opaque {
            OpaqueRegions::from_slice(&[Rectangle::from_size(self.rect.size)])
        } else {
            OpaqueRegions::default()
        }
    }
}

impl RenderElement<VulkanRenderer> for PhysicalTexture {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        if frame.context_id() != self.context_id {
            warn!("cannot draw a physical texture of another renderer");
            return Ok(());
        }
        if let Some(presentation) = self.presentation {
            frame.set_presentation(presentation.brightness, presentation.tint);
        }
        frame.render_texture_from_to(&self.texture, src, dst, damage, opaque_regions, Transform::Normal, 1.0)
    }

    fn underlying_storage(&self, _renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        // Always composited: a frozen picture is never scanned out in place of the client
        // buffers under it (03 SH-8).
        None
    }
}

/// A soft drop shadow (02 §6.2), drawn analytically by the GPU ([`VulkanFrame::draw_shadow`]):
/// no texture, exact at every scale.
///
/// Its geometry is the shadow's box grown by the blur's reach (3σ), cut to wherever the shadow
/// may show; the box is kept relative to that geometry, so a shadow that only moves (a sliding
/// popup) keeps its commit and the damage tracker damages the old and the new place alone. The
/// commit moves when the box, its corners, the blur or the colour change. A shadow is never
/// opaque and never scanned out.
#[derive(Debug)]
pub struct ShadowElement {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
    /// The shadow, its box relative to `geometry`'s origin.
    shadow: ShadowParams,
}

impl ShadowElement {
    /// The shadow `shadow` (its box relative to `geometry`'s origin) drawn over `geometry`
    /// (physical, relative to the output) as element `id` at `commit`.
    pub fn new(id: Id, commit: CommitCounter, geometry: Rectangle<i32, Physical>, shadow: ShadowParams) -> Self {
        ShadowElement {
            id,
            commit,
            geometry,
            shadow,
        }
    }

    /// The shadow, its box in the output's physical space.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn shadow(&self) -> ShadowParams {
        self.shadow.moved(self.geometry.loc)
    }
}

impl Element for ShadowElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size(
            self.geometry
                .size
                .to_f64()
                .to_logical(1.0)
                .to_buffer(1.0, Transform::Normal),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }
}

impl RenderElement<VulkanRenderer> for ShadowElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        // `dst` is where the tracker placed the geometry this frame: the box goes with it.
        frame.draw_shadow(dst, damage, &self.shadow.moved(dst.loc));
        Ok(())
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

/// A client's cursor image resampled to the physical size it has on one output and converted to
/// the output's encoding, drawn 1:1 so the DRM compositor can copy it to the cursor plane.
#[derive(Clone)]
pub struct ClientCursor {
    pub buffer: MemoryRenderBuffer,
    /// The buffer's size in pixels and the logical size to draw it at.
    pub px: Size<i32, BufferCoords>,
    pub logical: Size<i32, Logical>,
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
    client_cursor: Option<&ClientCursor>,
    location: Point<f64, Logical>,
    scale: Scale<f64>,
    output_color: &OutputColorState,
) -> Vec<SkarnRenderElement> {
    match cursor_status {
        CursorImageStatus::Hidden => Vec::new(),
        CursorImageStatus::Named(_) => {
            let (position, px, logical) = named_cursor_placement(frame, location, scale);
            encoded_cursor_element(renderer, cursor_buffer, position, Some((px, logical)), output_color)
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
                Some(converted) => encoded_cursor_element(
                    renderer,
                    &converted.buffer,
                    position,
                    Some((converted.px, converted.logical)),
                    output_color,
                ),
                None => surface_tree_elements(renderer, surface, position, scale, Kind::Cursor, output_color),
            }
        }
    }
}

/// Builds the render elements for the pointer in a screen capture: the pointer at `pointer`
/// (global logical coordinates) in a capture whose top-left corner shows the global point
/// `origin`, drawn at the capture's `scale`; `now` is the clock time that picks the frame of
/// an animated cursor.
///
/// A capture is rendered in [`OutputColorState::SDR`] whatever mode the output is in, so a
/// named cursor is drawn from the frame's own sRGB image instead of the display's converted
/// copy, and a client cursor surface as its surface tree. The image is picked for `scale` the
/// way the display picks it for the output scale, so an output capture shows the pointer at the
/// size and position the screen does. A hidden pointer yields nothing; whether the pointer is
/// over the captured area at all is up to the caller.
// Called from the capture scene only (`src/capture/scene.rs`).
pub fn capture_pointer_elements(
    renderer: &mut VulkanRenderer,
    cursor: &Cursor,
    status: &CursorImageStatus,
    pointer: Point<f64, Logical>,
    origin: Point<f64, Logical>,
    scale: Scale<f64>,
    now: Duration,
) -> Vec<SkarnRenderElement> {
    let frame = cursor.icon(cursor_icon(status), scale.x, now);
    pointer_elements(renderer, status, &frame, &frame.buffer, None, pointer - origin, scale, &OutputColorState::SDR)
}

/// The compositor image shape for `status`: the named shape, else the arrow. A hidden pointer
/// or a client cursor surface draws no compositor image, but [`pointer_elements`] still takes
/// a frame.
fn cursor_icon(status: &CursorImageStatus) -> CursorIcon {
    match status {
        CursorImageStatus::Named(icon) => *icon,
        _ => CursorIcon::Default,
    }
}

/// Where the named cursor image `frame` goes for a pointer at `location` (logical, relative to
/// the target's top-left corner) drawn at `scale`: the image's top-left corner in physical
/// pixels, its size in pixels and the logical size to draw it at.
///
/// The image was picked for this scale ([`Cursor::icon`]), so it is drawn 1:1 in physical
/// pixels: the hotspot is in image pixels, and `src`/`size` map the whole texture to its
/// physical size (rounded to whole logical pixels at fractional scales).
pub(crate) fn named_cursor_placement(
    frame: &CursorFrame,
    location: Point<f64, Logical>,
    scale: Scale<f64>,
) -> (Point<i32, Physical>, Size<i32, BufferCoords>, Size<i32, Logical>) {
    let position = location.to_physical(scale) - frame.hotspot.to_f64().to_physical(Scale::from(1.0));
    let px = Size::<i32, BufferCoords>::from((frame.width as i32, frame.height as i32));
    let logical = Size::<i32, Logical>::from((
        (frame.width as f64 / scale.x).round().max(1.0) as i32,
        (frame.height as f64 / scale.y).round().max(1.0) as i32,
    ));
    (position.to_i32_round(), px, logical)
}

/// Whether the named pointer image of `pixels` across is drawn at exactly that size at `scale`. It
/// is when rounding its logical size (`named_cursor_placement`) and scaling that back lands on the
/// same pixel count; when it does not, the element is a pixel or so off its buffer's size and the DRM
/// compositor cannot copy it to the cursor plane (its copy needs the element and the buffer the same
/// size), so the pointer is composited into the primary plane. Themes have 24, 32, 48 px images:
/// all fine at 1.5; 40 or 64 px are not.
/// What decides whether the topmost client surface of `elements` can be scanned out: how many
/// elements other than the pointer and padding are in front of it, and whether its pixels are in the
/// output's encoding, it is rounded or translucent. `None` when the list has no client surface.
pub fn scanout_check(
    elements: &[SkarnRenderElement],
    planes_allowed: bool,
    states: &RenderElementStates,
) -> Option<super::pacing::ScanoutCheck> {
    let mut above = 0;
    for element in elements {
        match element {
            SkarnRenderElement::Surface(surface) if surface.kind() != Kind::Cursor => {
                return Some(super::pacing::ScanoutCheck {
                    planes_allowed,
                    above,
                    passthrough: surface.is_passthrough(),
                    corner: surface.has_corner(),
                    alpha: surface.alpha(),
                    verdict: plane_verdict(states, element.id()),
                });
            }
            SkarnRenderElement::Pad(_) => {}
            other if other.kind() == Kind::Cursor => {}
            _ => above += 1,
        }
    }
    None
}

/// What the DRM compositor said of the element when it was not put on the primary plane.
fn plane_verdict(states: &RenderElementStates, id: &Id) -> super::pacing::PlaneVerdict {
    use super::pacing::PlaneVerdict;
    match states.states.get(id).map(|state| state.presentation_state) {
        Some(RenderElementPresentationState::Rendering { reason: Some(RenderingReason::FormatUnsupported) }) => {
            PlaneVerdict::Format
        }
        Some(RenderElementPresentationState::Rendering { reason: Some(RenderingReason::ScanoutFailed) }) => {
            PlaneVerdict::Test
        }
        _ => PlaneVerdict::Unknown,
    }
}

/// What a fullscreen window's buffer and colour were when it was not scanned out: the facts to
/// read the refusal with, written to the log when they change.
#[derive(Clone, Debug, PartialEq)]
pub struct ScanoutFacts {
    /// The buffer's fourcc, modifier and size, when it is a dma-buf.
    pub buffer: Option<(String, u64, i32, i32)>,
    /// The window's image description, and the output's.
    pub source: String,
    pub output: String,
    /// Whether the window's pixels are in the output's encoding.
    pub passthrough: bool,
    /// The presentation state the DRM compositor gave it.
    pub state: String,
}

/// The facts of the topmost client surface of `elements` (the one [`scanout_check`] looks at).
pub fn scanout_facts(
    elements: &[SkarnRenderElement],
    renderer: &mut VulkanRenderer,
    output: &OutputColorState,
    states: &RenderElementStates,
) -> Option<ScanoutFacts> {
    for element in elements {
        if let SkarnRenderElement::Surface(surface) = element {
            if surface.kind() == Kind::Cursor {
                continue;
            }
            let buffer = match surface.inner().underlying_storage(renderer) {
                Some(UnderlyingStorage::Wayland(buffer)) => {
                    smithay::wayland::dmabuf::get_dmabuf(buffer).ok().map(|dmabuf| {
                        use smithay::backend::allocator::Buffer as _;
                        let format = dmabuf.format();
                        let size = dmabuf.size();
                        (format!("{:?}", format.code), u64::from(format.modifier), size.w, size.h)
                    })
                }
                _ => None,
            };
            return Some(ScanoutFacts {
                buffer,
                source: surface.source().to_string(),
                output: output.description.to_string(),
                passthrough: surface.is_passthrough(),
                state: states
                    .states
                    .get(element.id())
                    .map_or_else(|| "unknown".to_owned(), |state| format!("{:?}", state.presentation_state)),
            });
        }
    }
    None
}

pub fn fits_cursor_plane(pixels: u32, scale: f64) -> bool {
    let logical = (f64::from(pixels) / scale).round().max(1.0);
    (logical * scale).round() as u32 == pixels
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
    /// The session is locked: the generation of the lock the list shows, and whether the
    /// output's lock surface is in it ([`crate::lock`]; the backend reports it for `locked`).
    pub lock: Option<(u64, bool)>,
    /// Where the elements below every window begin in the list (the layers below the windows and
    /// the wallpaper band): the start of what an `xray` backdrop blurs. `None` in the fullscreen and
    /// lock lists, which have no backdrops. The index is in the list as built; the padding moves it
    /// ([`padded_index`]).
    pub xray_start: Option<usize>,
}

/// Whether a frame is composed in linear light: `[general] linear_blending` (`asked`), on a
/// device that draws FP16, and neither real HDR content in the frame (`hdr_content`,
/// [`OutputContent::hdr_content`]) nor a fullscreen window covering the output (`fullscreen`,
/// [`OutputContent::fullscreen_window`]).
pub fn blends_linear(asked: bool, hdr_content: bool, fullscreen: bool, renderer: &VulkanRenderer) -> bool {
    let fp16 = smithay::backend::allocator::Fourcc::Abgr16161616f;
    asked && !hdr_content && !fullscreen && renderer.offscreen_formats().contains(&fp16)
}

/// The index in `padded` of the element that was at `original` in the list before
/// [`crate::backend::padding::Padding::apply`] put pads into it (or `padded.len()` when there are
/// not that many elements).
pub fn padded_index(padded: &[SkarnRenderElement], original: usize) -> usize {
    padded
        .iter()
        .enumerate()
        .filter(|(_, element)| !matches!(element, SkarnRenderElement::Pad(_)))
        .nth(original)
        .map_or(padded.len(), |(index, _)| index)
}

/// The elements of the layer surfaces of `map` that are on one of `layers`, front to back.
///
/// `layers` is a set rather than one layer so that the caller keeps the stacking order the map
/// gives (overlay above top, and within a layer the most recently mapped in front).
///
/// A layer surface that is blurred (`blur`, a rule or its client's request) gets its backdrop
/// right behind its own elements.
#[allow(clippy::too_many_arguments)]
fn layer_elements(
    map: &LayerMap,
    layers: &[smithay::wayland::shell::wlr_layer::Layer],
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
    hidden: Hidden<'_>,
    mut blur: Option<&mut BlurScene<'_>>,
) -> Vec<SkarnRenderElement> {
    let mut elements = Vec::new();
    for surface in map
        .layers()
        .rev()
        .filter(|surface| layers.contains(&surface.layer()) && !hidden(surface.wl_surface()))
    {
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
                layer_alpha(surface, EffectsMode::Display),
            );
        let surface_elements: Vec<SkarnRenderElement> = surface_elements
            .into_iter()
            .map(|element| {
                let source = descriptions.get(element.id());
                content.hdr_content |= source.is_hdr();
                SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
            })
            .collect();
        let backdrop = blur.as_deref_mut().and_then(|blur| blur.layer(surface, geometry, &surface_elements));
        elements.extend(surface_elements);
        // Behind the surface's own elements: what is in front of the backdrop is drawn over it.
        elements.extend(backdrop);
    }
    elements
}

/// The elements of a lock surface's tree at the output's origin, front to back, tagged with
/// their image descriptions like a layer surface's. `content` learns whether any is HDR.
fn lock_surface_elements(
    surface: &WlSurface,
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
) -> Vec<SkarnRenderElement> {
    let mut descriptions = SurfaceDescriptions::default();
    descriptions.add_surface_tree(surface);
    render_elements_from_surface_tree::<VulkanRenderer, WaylandSurfaceRenderElement<VulkanRenderer>>(
        renderer,
        surface,
        Point::<i32, Physical>::default(),
        scale,
        1.0,
        Kind::Unspecified,
    )
    .into_iter()
    .map(|element| {
        let source = descriptions.get(element.id());
        content.hdr_content |= source.is_hdr();
        SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
    })
    .collect()
}

/// Assembles the element list the display shows on `output`: [`output_elements_at`] at the
/// output's own scale.
///
/// `marks` receives the groups of the list (the overlays, the panel's front bands, the bar, each
/// window), for [`crate::backend::padding::Padding::apply`]. `blur` is the display's blur
/// ([`crate::effects::blurred`]): the backdrops of the blurred windows and layer surfaces go into the
/// list; a capture's list has none.
#[allow(clippy::too_many_arguments)]
pub fn output_elements(
    output: &Output,
    space: &Space<Window>,
    decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>,
    renderer: &mut VulkanRenderer,
    output_color: &OutputColorState,
    shell: Option<&mut ShellScene<'_>>,
    marks: &mut Vec<Mark>,
    blur: Option<&mut BlurScene<'_>>,
    anim: Option<&AnimScene<'_>>,
) -> (Vec<SkarnRenderElement>, Color32F, OutputContent) {
    let scale = Scale::from(output.current_scale().fractional_scale());
    output_elements_with(
        output,
        space,
        decorations,
        custom,
        renderer,
        output_color,
        scale,
        &|_| false,
        shell,
        Some(marks),
        blur,
        anim,
        // The display shows every window.
        false,
    )
}

/// Assembles the complete element list for `output` drawn at `scale` for the colour state
/// `output_color`, the clear colour to use and a summary of the content.
///
/// `custom` holds the elements that go on top (pointer, drag icon, overlays). If a window is
/// fullscreen on the output only that window is rendered (see the module documentation);
/// otherwise every window of the space that overlaps the output is rendered front to back,
/// each followed by its decoration.
///
/// Locations are physical pixels at `scale` relative to the output's top-left corner, so a scale
/// other than the output's draws the same layout at another resolution. The display passes the
/// output's scale and colour state ([`output_elements`]); a capture passes the scale of its
/// buffer and [`OutputColorState::SDR`], and the renderer has to be in the same colour state
/// when the list is drawn.
///
/// `shell` is the panel's part (02 §11.1): its bands go where they belong in the list, drawn at
/// the list's scale. `None` (the panel is off, or has no surface) is S1's list.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))] // Captures go through `output_elements_with` now; tests use these.
pub fn output_elements_at(
    output: &Output,
    space: &Space<Window>,
    decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>,
    renderer: &mut VulkanRenderer,
    output_color: &OutputColorState,
    scale: Scale<f64>,
    shell: Option<&mut ShellScene<'_>>,
) -> (Vec<SkarnRenderElement>, Color32F, OutputContent) {
    output_elements_except(output, space, decorations, custom, renderer, output_color, scale, &|_| false, shell, None)
}

/// `rect` as the animations' rectangle.
fn frame_rect(rect: Rectangle<i32, Logical>) -> crate::anim::Rect {
    crate::anim::Rect::new(
        f64::from(rect.loc.x),
        f64::from(rect.loc.y),
        f64::from(rect.size.w),
        f64::from(rect.size.h),
    )
}

/// A number per window, in the order the display first drew it, that stays with it.
struct WindowSeq(u64);

fn window_seq(window: &Window) -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    window
        .user_data()
        .get_or_insert_threadsafe(|| WindowSeq(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)))
        .0
}

/// The box around everything a group draws.
fn bounding_box(group: &[SkarnRenderElement], scale: Scale<f64>) -> Rectangle<i32, Physical> {
    let mut boxes = group.iter().map(|element| element.geometry(scale)).filter(|rect| !rect.is_empty());
    let Some(first) = boxes.next() else {
        return Rectangle::default();
    };
    let (mut x0, mut y0) = (first.loc.x, first.loc.y);
    let (mut x1, mut y1) = (first.loc.x + first.size.w, first.loc.y + first.size.h);
    for rect in boxes {
        x0 = x0.min(rect.loc.x);
        y0 = y0.min(rect.loc.y);
        x1 = x1.max(rect.loc.x + rect.size.w);
        y1 = y1.max(rect.loc.y + rect.size.h);
    }
    Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into())
}

/// Puts the windows of a display list (front to back) in the order that changes least: the order
/// only matters between windows whose drawings overlap, shadows and popups included, so windows
/// that do not overlap stay in the order they were first drawn in, whatever was raised last.
/// Raising a window that overlaps nothing then changes nothing in the list, where it used to move
/// the window to the front and redraw it and every window it passed over completely (the damage
/// tracker damages an element whose position among the visible ones changed,
/// [`crate::backend::padding`]). A window comes as soon as every window that overlaps it and is
/// in front of it has come; among those that can, the oldest first.
fn stable_order(groups: &mut Vec<(Window, Vec<SkarnRenderElement>)>, scale: Scale<f64>) {
    if groups.len() < 2 {
        return;
    }
    let boxes: Vec<Rectangle<i32, Physical>> = groups.iter().map(|(_, group)| bounding_box(group, scale)).collect();
    let seqs: Vec<u64> = groups.iter().map(|(window, _)| window_seq(window)).collect();
    let order = stable_permutation(&boxes, &seqs);
    let mut taken: Vec<Option<(Window, Vec<SkarnRenderElement>)>> = std::mem::take(groups).into_iter().map(Some).collect();
    groups.extend(order.into_iter().filter_map(|index| taken[index].take()));
}

/// The indices of `boxes` (front to back) in the order [`stable_order`] wants, `seqs` being the
/// age of each.
fn stable_permutation(boxes: &[Rectangle<i32, Physical>], seqs: &[u64]) -> Vec<usize> {
    let n = boxes.len();
    let mut placed = vec![false; n];
    let mut order = Vec::with_capacity(n);
    while order.len() < n {
        let next = (0..n)
            .filter(|&i| !placed[i])
            .filter(|&i| !(0..i).any(|front| !placed[front] && boxes[front].overlaps(boxes[i])))
            .min_by_key(|&i| seqs[i])
            .expect("the frontmost window left can always come");
        placed[next] = true;
        order.push(next);
    }
    order
}

/// Records where a group of the list is, if the caller wants to know ([`crate::backend::padding`]).
fn note(marks: &mut Option<&mut Vec<Mark>>, slot: Slot, range: std::ops::Range<usize>) {
    if let Some(marks) = marks.as_deref_mut() {
        marks.push(Mark { slot, range });
    }
}

/// Which client surfaces a list leaves out: the screenshot tool's `hide_pid` (contract A36).
pub type Hidden<'a> = &'a dyn Fn(&WlSurface) -> bool;

/// Whether `window` is left out by `hidden`: a Wayland window whose toplevel surface it names,
/// with its popups and its decoration. X11 windows are never left out (their surfaces belong to
/// XWayland, not to their application).
fn is_hidden(window: &Window, hidden: Hidden<'_>) -> bool {
    window.toplevel().is_some_and(|toplevel| hidden(toplevel.wl_surface()))
}

/// [`output_elements_at`] without the windows and layer surfaces `hidden` names (a window goes
/// with its popups and its decoration). What they covered shows through, as if they were not
/// mapped; a hidden fullscreen window leaves its black background.
///
/// The panel's bands (`shell`), front to back: the popup band in front of the overlay layer, the
/// toast band between the overlay and the top layer, the bar band in front of the windows, the
/// wallpaper band behind the background layer. Over a fullscreen window only the popup band, and
/// only while a popup is open there (else the list is S1's, and the window can still go straight
/// to a plane). While the session is locked none: the lock screen's UI is the secure band, an
/// overlay, which is in `custom` for the display and in no capture (A10, L3).
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(dead_code))] // Captures go through `output_elements_with` now; tests use these.
pub fn output_elements_except(
    output: &Output,
    space: &Space<Window>,
    decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>,
    renderer: &mut VulkanRenderer,
    output_color: &OutputColorState,
    scale: Scale<f64>,
    hidden: Hidden<'_>,
    shell: Option<&mut ShellScene<'_>>,
    marks: Option<&mut Vec<Mark>>,
) -> (Vec<SkarnRenderElement>, Color32F, OutputContent) {
    output_elements_with(output, space, decorations, custom, renderer, output_color, scale, hidden, shell, marks, None, None, false)
}

/// [`output_elements_except`] with the blur: every window and layer surface that is blurred has its
/// backdrop placed behind its own elements (contract §4.7), and a fullscreen or locked output's
/// list has none (there is nothing behind what it shows). `blur` is the display's; captures pass
/// `None` until they have a context of their own.
///
/// `shield`: the list is a screen capture's, in which the windows marked "no screen cast" are
/// opaque black rectangles ([`crate::capture::shield`]); the display's and the screenshot tool's
/// lists draw every window.
#[allow(clippy::too_many_arguments)]
pub fn output_elements_with(
    output: &Output,
    space: &Space<Window>,
    decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>,
    renderer: &mut VulkanRenderer,
    output_color: &OutputColorState,
    scale: Scale<f64>,
    hidden: Hidden<'_>,
    mut shell: Option<&mut ShellScene<'_>>,
    mut marks: Option<&mut Vec<Mark>>,
    mut blur: Option<&mut BlurScene<'_>>,
    anim: Option<&AnimScene<'_>>,
    shield: bool,
) -> (Vec<SkarnRenderElement>, Color32F, OutputContent) {
    let mut content = OutputContent::default();
    let mut elements = custom;
    // The windows this list shows black, if it is a capture's and any is marked.
    let shielded: Vec<Window> = if shield {
        crate::window::shielded_windows(&space.elements().cloned().collect::<Vec<_>>())
    } else {
        Vec::new()
    };
    // The pointer leads the list; the overlays after it are the first group ([`crate::backend::padding`]).
    let custom_len = elements.len();
    let pointer_len = elements.iter().take_while(|element| element.kind() == Kind::Cursor).count();
    note(&mut marks, Slot::Overlays, pointer_len..custom_len);
    let band = |shell: &mut Option<&mut ShellScene<'_>>,
                band: Band,
                decorations: &mut Decorations,
                renderer: &mut VulkanRenderer,
                blur: Option<&mut BlurScene<'_>>| match shell {
        Some(shell) => shell.band(band, output, renderer, decorations, scale, output_color, blur),
        None => Vec::new(),
    };

    // While the session is locked the output shows its lock surface over the lock's colour, and
    // nothing of the session: no window, no layer surface (01 W35). Captures of the output come
    // through here too, so they show the lock screen (and never the secure band).
    if let Some(view) = crate::lock::lock_view(output) {
        let surface = view.surface.as_ref().filter(|surface| surface.alive());
        if let Some(surface) = surface {
            elements.extend(lock_surface_elements(
                surface,
                renderer,
                scale,
                output_color,
                &mut content,
            ));
        }
        content.lock = Some((view.generation, surface.is_some()));
        return (elements, view.color, content);
    }

    // A window whose frame is moving (it just went fullscreen) is drawn with the desktop around it
    // until it arrives: the list is the covering one only after the animation.
    let anim = anim.filter(|scene| scene.anim.is_active());
    let covering = crate::shell::fullscreen_window(output).filter(|window| !anim.is_some_and(|scene| scene.anim.blocks_cover(window)));
    if let Some(window) = covering {
        content.fullscreen_window = true;
        // An open popup of the panel is drawn over it (a key-opened launcher, 02 Q4); the bar,
        // the toasts and the wallpaper are not.
        if shell.as_ref().is_some_and(|shell| shell.has_popup(output)) {
            elements.extend(band(&mut shell, Band::Popup, decorations, renderer, None));
        }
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
            hidden,
            None,
        ));
        // Its dialogs, front to back, between the overlay layer and the window.
        if let Some(output_geometry) = space.output_geometry(output) {
            let stack: Vec<Window> = space.elements().cloned().collect();
            let dialogs = crate::window::transient_descendants(&stack, &window, crate::window::transient_parent_window);
            for dialog in dialogs.iter().rev().filter(|dialog| !is_hidden(dialog, hidden)) {
                if shielded.contains(dialog) {
                    elements.extend(crate::capture::shield::shield_elements(
                        dialog,
                        space,
                        decorations,
                        output_geometry,
                        scale,
                        output_color,
                    ));
                    continue;
                }
                elements.extend(framed_window_elements(
                    dialog,
                    space,
                    decorations,
                    output_geometry,
                    renderer,
                    scale,
                    output_color,
                    &mut content,
                    EffectsMode::Display,
                ));
            }
        }
        // A hidden one leaves its black background; a shielded one is that black, all of it.
        if is_hidden(&window, hidden) || shielded.contains(&window) {
            return (elements, CLEAR_COLOR_FULLSCREEN, content);
        }
        let mut descriptions = SurfaceDescriptions::default();
        descriptions.add_window(&window);
        content.fullscreen = window
            .wl_surface()
            .and_then(|surface| ColorManagementState::surface_description(&surface));
        let window_elements: Vec<WaylandSurfaceRenderElement<VulkanRenderer>> =
            window_surface_elements(
                &window,
                renderer,
                (0, 0).into(),
                scale,
                window_alpha_with(&window, EffectsMode::Display, true),
            );
        let window_group: Vec<SkarnRenderElement> = window_elements
            .into_iter()
            .map(|element| {
                let source = descriptions.get(element.id());
                content.hdr_content |= source.is_hdr();
                SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color))
            })
            .collect();
        // A covering window that just opened only fades (no scale effect on the direct-scanout path);
        // while it does it is composited, and it is scanned out again as soon as the fade ends.
        let window_group = match (anim, space.output_geometry(output)) {
            (Some(scene), Some(area)) => scene.wrap_window(&window, output, window_group, frame_rect(area), area.loc, scale, area.size.w),
            _ => window_group,
        };
        elements.extend(window_group);
        return (elements, CLEAR_COLOR_FULLSCREEN, content);
    }

    let Some(output_geometry) = space.output_geometry(output) else {
        warn!(output = output.name(), "cannot render: the output is not mapped in the space");
        return (elements, CLEAR_COLOR, content);
    };
    let map = layer_map_for_output(output);
    let (overlay_layer, top_layer) = if shell.is_some() {
        // Each layer on its own, so the toast band goes between them.
        let (overlay, top) = crate::layer::ABOVE.split_at(1);
        (
            layer_elements(&map, overlay, renderer, scale, output_color, &mut content, hidden, blur.as_deref_mut()),
            layer_elements(&map, top, renderer, scale, output_color, &mut content, hidden, blur.as_deref_mut()),
        )
    } else {
        let above = layer_elements(
            &map,
            &crate::layer::ABOVE,
            renderer,
            scale,
            output_color,
            &mut content,
            hidden,
            blur.as_deref_mut(),
        );
        (above, Vec::new())
    };
    let below = layer_elements(
        &map,
        &crate::layer::BELOW,
        renderer,
        scale,
        output_color,
        &mut content,
        hidden,
        blur.as_deref_mut(),
    );
    drop(map);
    elements.extend(band(&mut shell, Band::Popup, decorations, renderer, blur.as_deref_mut()));
    elements.extend(overlay_layer);
    elements.extend(band(&mut shell, Band::Toast, decorations, renderer, blur.as_deref_mut()));
    elements.extend(top_layer);
    note(&mut marks, Slot::Front, custom_len..elements.len());
    let bar_start = elements.len();
    elements.extend(band(&mut shell, Band::Bar, decorations, renderer, blur.as_deref_mut()));
    note(&mut marks, Slot::Bar, bar_start..elements.len());

    // All windows overlapping the output by geometry, not only those the space already
    // attributes to it: a window that just moved here must be drawn before the next
    // `Space::refresh`. Front to back, like `Space::render_elements_for_output`.
    let mut groups: Vec<(Window, Vec<SkarnRenderElement>)> = Vec::new();
    for window in space.elements().rev().filter(|window| !is_hidden(window, hidden)) {
        if shielded.contains(window) {
            let group = crate::capture::shield::shield_elements(
                window,
                space,
                decorations,
                output_geometry,
                scale,
                output_color,
            );
            if !group.is_empty() {
                groups.push((window.clone(), group));
            }
            continue;
        }
        let group = framed_window_elements_blurred(
            window,
            space,
            decorations,
            output_geometry,
            renderer,
            scale,
            output_color,
            &mut content,
            EffectsMode::Display,
            blur.as_deref_mut(),
        );
        if group.is_empty() {
            continue;
        }
        let group = match anim {
            Some(scene) => {
                let frame = decoration_frame(decorations, space, window)
                    .map(|(rect, _)| rect)
                    .or_else(|| space.element_geometry(window));
                match frame {
                    Some(frame) => scene.wrap_window(window, output, group, frame_rect(frame), output_geometry.loc, scale, output_geometry.size.w),
                    None => group,
                }
            }
            None => group,
        };
        groups.push((window.clone(), group));
    }
    // What left the layout but is still going: closing windows, minimizing ones, the workspace that
    // was switched away from. In front of the windows, below the layers.
    if let Some(scene) = anim {
        let live: Vec<&Window> = groups.iter().map(|(window, _)| window).collect();
        let ghosts = scene.ghost_groups(output, scale, output_geometry.size.w, &live);
        for (index, ghost) in ghosts.into_iter().enumerate() {
            groups.insert(index, ghost);
        }
    }
    // The display keeps windows that do not overlap in the same order whatever was raised last
    // (see [`stable_order`]); captures keep the stacking order.
    if marks.is_some() {
        stable_order(&mut groups, scale);
    }
    for (window, group) in groups {
        let start = elements.len();
        elements.extend(group);
        note(&mut marks, Slot::Window(window), start..elements.len());
    }
    // What an `xray` backdrop blurs begins here: below every window.
    content.xray_start = Some(elements.len());
    elements.extend(below);
    elements.extend(band(&mut shell, Band::Wallpaper, decorations, renderer, blur));
    (elements, CLEAR_COLOR, content)
}

/// The elements of `window` on the output at `output_geometry`, front to back: its surfaces and
/// popups, then its decoration and, where `[shadows] windows` has it cast one, its shadow. Nothing when neither the window nor its frame overlaps the
/// output. `content` learns whether any of its surfaces is HDR.
///
/// `mode` says whether the window shows its rules' opacity ([`EffectsMode::Display`]: the display
/// and every output capture) or the client's own pixels ([`EffectsMode::Raw`]: a capture of the
/// window). Its popups are never translucent, and neither is its decoration.
#[allow(clippy::too_many_arguments)]
pub(crate) fn framed_window_elements(
    window: &Window,
    space: &Space<Window>,
    decorations: &mut Decorations,
    output_geometry: Rectangle<i32, Logical>,
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
    mode: EffectsMode,
) -> Vec<SkarnRenderElement> {
    framed_window_elements_blurred(
        window,
        space,
        decorations,
        output_geometry,
        renderer,
        scale,
        output_color,
        content,
        mode,
        None,
    )
}

/// [`framed_window_elements`] with the window's backdrop: when `blur` has one for it (a rule or its
/// client's request, and something of it translucent), it is the last element of the group, behind
/// the surfaces and the decoration: what it blurs is everything behind the window, so the window's
/// own titlebar and border, which a backdrop never covers, are in front of it and in no beneath
/// list (a hover on the titlebar re-blurs nothing).
#[allow(clippy::too_many_arguments)]
pub(crate) fn framed_window_elements_blurred(
    window: &Window,
    space: &Space<Window>,
    decorations: &mut Decorations,
    output_geometry: Rectangle<i32, Logical>,
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
    mode: EffectsMode,
    blur: Option<&mut BlurScene<'_>>,
) -> Vec<SkarnRenderElement> {
    let (Some(bbox), Some(location)) = (space.element_bbox(window), space.element_location(window)) else {
        return Vec::new();
    };
    let frame = decoration_frame(decorations, space, window);
    let overlaps = output_geometry.overlaps(bbox)
        || frame
            .as_ref()
            .map(|(rect, _)| output_geometry.overlaps(*rect))
            .unwrap_or(false);
    if !overlaps {
        return Vec::new();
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
    let window_elements = window_surface_elements(
        window,
        renderer,
        render_location.to_physical_precise_round(scale),
        scale,
        window_alpha(window, mode),
    );
    let mut elements: Vec<SkarnRenderElement> = window_elements
        .into_iter()
        .map(|element| {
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
        })
        .collect();
    // The blur is the display's: a window capture has none.
    let backdrop = match blur.filter(|_| mode == EffectsMode::Display) {
        Some(blur) => {
            let geometry = match &frame {
                Some((rect, layout)) => crate::decor::physical_rect(rect.loc - output_geometry.loc, layout.client, scale),
                None => crate::decor::physical_rect(
                    location - output_geometry.loc,
                    Rectangle::from_size(window.geometry().size),
                    scale,
                ),
            };
            let place = WindowPlace {
                origin: render_location,
                geometry,
                client_clip,
            };
            blur.window(window, &place, &elements)
        }
        None => None,
    };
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
        // The window's shadow (`[shadows] windows`), behind its surfaces and its frame, in front
        // of its backdrop. A capture of the window alone has none: it is not of the window.
        if mode == EffectsMode::Display {
            elements.extend(decorations.window_shadow(
                window,
                &layout,
                rect.loc,
                output_geometry.loc,
                scale,
                output_color,
                window_alpha(window, mode),
            ));
        }
    }
    elements.extend(backdrop);
    elements
}

/// The elements `window` is drawn with when its geometry's corner is at `location` (global
/// logical pixels) and the frame they stand in (the decoration's, else the client's), for a
/// window that is about to leave the layout (an animation's ghost, [`crate::anim`]). Like
/// [`framed_window_elements`], but the window need not be in the space, and there is no blur: the
/// elements hold their own textures and buffers, so they can be drawn after the window is gone.
#[allow(clippy::too_many_arguments)]
pub(crate) fn window_elements_at(
    window: &Window,
    location: Point<i32, Logical>,
    decorations: &mut Decorations,
    output_geometry: Rectangle<i32, Logical>,
    renderer: &mut VulkanRenderer,
    scale: Scale<f64>,
    output_color: &OutputColorState,
    content: &mut OutputContent,
) -> (Vec<SkarnRenderElement>, Rectangle<i32, Logical>) {
    let client = Rectangle::new(location, window.geometry().size);
    let frame = crate::decor::frame_layout_for(decorations.config(), window)
        .map(|layout| (Rectangle::new(client.loc - layout.client.loc, layout.size), layout));
    let mut descriptions = SurfaceDescriptions::default();
    descriptions.add_window(window);
    let render_location = location - window.geometry().loc - output_geometry.loc;
    let client_clip = frame.as_ref().and_then(|(rect, layout)| {
        let client = crate::decor::physical_rect(rect.loc - output_geometry.loc, layout.client, scale);
        let radii = layout.client_radii().map(|radius| radius * scale.x as f32);
        Some(CornerClip { rect: client, radii }).filter(CornerClip::rounds)
    });
    let window_elements = window_surface_elements(
        window,
        renderer,
        render_location.to_physical_precise_round(scale),
        scale,
        window_alpha(window, EffectsMode::Display),
    );
    let mut elements: Vec<SkarnRenderElement> = window_elements
        .into_iter()
        .map(|element| {
            let source = descriptions.get(element.id());
            content.hdr_content |= source.is_hdr();
            let corner = client_clip.filter(|clip| {
                let geometry = element.geometry(scale);
                let tolerance = Rectangle::new(clip.rect.loc - Point::from((1, 1)), clip.rect.size + Size::from((2, 2)));
                geometry.is_empty() || tolerance.contains_rect(geometry)
            });
            SkarnRenderElement::Surface(ColorManaged::new(element, source, output_color).with_corner(corner))
        })
        .collect();
    let rect = match frame {
        Some((rect, layout)) => {
            elements.extend(decorations.window_elements(
                renderer,
                window,
                &layout,
                rect.loc,
                output_geometry.loc,
                scale,
                output_color,
            ));
            // Its shadow leaves with it.
            elements.extend(decorations.window_shadow(
                window,
                &layout,
                rect.loc,
                output_geometry.loc,
                scale,
                output_color,
                window_alpha(window, EffectsMode::Display),
            ));
            rect
        }
        None => client,
    };
    (elements, rect)
}

/// The frame rectangle (global logical) and layout of `window`'s decoration; `None` for
/// fullscreen windows.
pub(crate) fn decoration_frame(
    decorations: &Decorations,
    space: &Space<Window>,
    window: &Window,
) -> Option<(Rectangle<i32, Logical>, crate::decor::FrameLayout)> {
    let layout = crate::decor::frame_layout_for(decorations.config(), window)?;
    let client = space.element_geometry(window)?;
    Some((Rectangle::new(client.loc - layout.client.loc, layout.size), layout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_planes_verdict_is_read_from_the_presentation_state() {
        use super::super::pacing::PlaneVerdict;
        use smithay::backend::renderer::element::RenderElementState;
        let id = Id::new();
        let state = |presentation_state| {
            let mut states = RenderElementStates { states: HashMap::new() };
            states.states.insert(id.clone(), RenderElementState { visible_area: 1, presentation_state, needs_capture: false });
            states
        };
        let rendering = |reason| RenderElementPresentationState::Rendering { reason };
        assert_eq!(
            plane_verdict(&state(rendering(Some(RenderingReason::FormatUnsupported))), &id),
            PlaneVerdict::Format
        );
        assert_eq!(
            plane_verdict(&state(rendering(Some(RenderingReason::ScanoutFailed))), &id),
            PlaneVerdict::Test
        );
        assert_eq!(plane_verdict(&state(rendering(None)), &id), PlaneVerdict::Unknown);
        assert_eq!(plane_verdict(&state(RenderElementPresentationState::ZeroCopy), &id), PlaneVerdict::Unknown);
        // An element the frame did not list says nothing.
        assert_eq!(
            plane_verdict(&RenderElementStates { states: HashMap::new() }, &id),
            PlaneVerdict::Unknown
        );
    }

    /// The built-in 24x24 arrow with its hotspot moved to `hotspot`.
    fn arrow(hotspot: (i32, i32)) -> CursorFrame {
        CursorFrame {
            hotspot: hotspot.into(),
            ..Cursor::fallback().frame(1.0, Duration::ZERO)
        }
    }

    #[test]
    fn named_cursors_are_drawn_one_to_one_in_physical_pixels() {
        let frame = arrow((4, 6));
        // Scale 1: the hotspot sits on the pointer; half pixels round away from zero.
        let (position, px, logical) = named_cursor_placement(&frame, (10.5, 20.25).into(), Scale::from(1.0));
        assert_eq!(position, Point::from((7, 14)));
        assert_eq!(px, Size::from((24, 24)));
        assert_eq!(logical, Size::from((24, 24)));
        // The location scales, the hotspot (image pixels) does not.
        let (position, px, logical) = named_cursor_placement(&frame, (100.0, 110.0).into(), Scale::from(1.5));
        assert_eq!(position, Point::from((146, 159)));
        assert_eq!(px, Size::from((24, 24)));
        assert_eq!(logical, Size::from((16, 16)));
        // 24 px are 19.2 logical pixels at 1.25, drawn as 19.
        let (_, _, logical) = named_cursor_placement(&frame, Point::default(), Scale::from(1.25));
        assert_eq!(logical, Size::from((19, 19)));
        // A capture scale below the smallest image keeps the image's own pixel size.
        let (_, _, logical) = named_cursor_placement(&frame, Point::default(), Scale::from(0.25));
        assert_eq!(logical, Size::from((96, 96)));
    }

    #[test]
    fn capture_pointers_are_placed_relative_to_the_capture_origin() {
        let frame = arrow((4, 6));
        let pointer = Point::<f64, Logical>::from((2020.0, 110.0));
        // An output capture of a scale 1.5 output at x = 1920 has its origin at the output's
        // corner: the pointer lands where the display draws it for the output-local location.
        let origin = Point::from((1920.0, 0.0));
        let display = named_cursor_placement(&frame, (100.0, 110.0).into(), Scale::from(1.5));
        assert_eq!(named_cursor_placement(&frame, pointer - origin, Scale::from(1.5)), display);
        // Left of and above the origin the image starts outside the buffer.
        let (position, _, _) = named_cursor_placement(&frame, pointer - Point::from((2100.0, 200.0)), Scale::from(1.0));
        assert_eq!(position, Point::from((-84, -96)));
    }

    #[test]
    fn captures_draw_the_named_shape_or_the_arrow() {
        assert_eq!(cursor_icon(&CursorImageStatus::Named(CursorIcon::Text)), CursorIcon::Text);
        assert_eq!(cursor_icon(&CursorImageStatus::default_named()), CursorIcon::Default);
        assert_eq!(cursor_icon(&CursorImageStatus::Hidden), CursorIcon::Default);
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn windows_that_do_not_overlap_keep_their_age_order_and_overlapping_ones_their_stacking() {
        // a (old) and b apart; c over a only. Named by age: a 1, b 2, c 3.
        let (a, b, c) = (rect(0, 0, 100, 50), rect(300, 0, 50, 50), rect(90, 0, 90, 50));
        let names = |order: &[usize], names: &[char]| -> String { order.iter().map(|&i| names[i]).collect() };
        // Front to back c, a, b: c stays in front of a; b, apart from both, comes first by age.
        let order = stable_permutation(&[c, a, b], &[3, 1, 2]);
        assert_eq!(names(&order, &['c', 'a', 'b']), "bca");
        // Raising b to the front changes nothing: it overlaps nothing.
        let order = stable_permutation(&[b, c, a], &[2, 3, 1]);
        assert_eq!(names(&order, &['b', 'c', 'a']), "bca");
        // Raising a over c puts a before c, as it must; b, apart from both, is drawn between.
        let order = stable_permutation(&[a, c, b], &[1, 3, 2]);
        assert_eq!(names(&order, &['a', 'c', 'b']), "abc");
        // Two windows that overlap keep the order they are stacked in, old or not.
        let boxes = [rect(0, 0, 100, 100), rect(50, 50, 100, 100)];
        assert_eq!(stable_permutation(&boxes, &[2, 1]), vec![0, 1]);
        assert_eq!(stable_permutation(&boxes, &[1, 2]), vec![0, 1]);
    }

    #[test]
    fn the_xray_start_follows_the_padding() {
        use crate::backend::padding::{Mark, Padding, Slot};

        let solid = |x: i32| {
            let element = SolidColorRenderElement::new(
                Id::new(),
                rect(x, 0, 10, 10),
                CommitCounter::default(),
                Color32F::new(1.0, 1.0, 1.0, 1.0),
                Kind::Unspecified,
            );
            SkarnRenderElement::Solid(ColorManaged::passthrough(element, &OutputColorState::SDR))
        };
        let scale = Scale::from(1.0);
        // The front group (2 elements), a window group (1), then what is below every window (2).
        let list = vec![solid(0), solid(20), solid(40), solid(60), solid(80)];
        let marks = [
            Mark { slot: Slot::Front, range: 0..2 },
            Mark { slot: Slot::Bar, range: 2..3 },
        ];
        let below = list[3].id().clone();
        let padded = Padding::default().apply(list, &marks, scale, (1000, 100).into());
        assert!(padded.len() > 5, "the groups were padded");
        let start = padded_index(&padded, 3);
        assert_eq!(padded[start].id(), &below, "the start is the same element, wherever the pads put it");
        // Past the end: the end.
        assert_eq!(padded_index(&padded, 5), padded.len());
    }

    #[test]
    fn cursor_images_that_are_not_drawn_at_their_size_cannot_use_the_cursor_plane() {
        for pixels in [24, 32, 48, 72, 96] {
            assert!(fits_cursor_plane(pixels, 1.5), "{pixels} px at 1.5");
        }
        for pixels in [40, 64] {
            assert!(!fits_cursor_plane(pixels, 1.5), "{pixels} px at 1.5");
        }
        assert!(fits_cursor_plane(24, 1.0) && fits_cursor_plane(24, 2.0));
        assert!(fits_cursor_plane(24, 1.25), "24 px at 1.25 are drawn as 19 * 1.25 = 23.75, which rounds back to 24");
    }

    #[test]
    fn captures_keep_srgb_exact_and_convert_hdr_content() {
        let solid = |kind| {
            SolidColorRenderElement::new(
                Id::new(),
                Rectangle::from_size((24, 24).into()),
                CommitCounter::default(),
                Color32F::new(1.0, 1.0, 1.0, 1.0),
                kind,
            )
        };
        // The capture pointer is tagged as the unconverted sRGB image: drawn as is.
        let pointer = ColorManaged::passthrough(solid(Kind::Cursor), &OutputColorState::SDR);
        assert_eq!(pointer.source(), ImageDescription::SDR_SRGB);
        assert!(pointer.is_passthrough());
        assert_eq!(pointer.kind(), Kind::Cursor);
        // HDR content in an SDR capture goes through the shader.
        let hdr = ColorManaged::new(solid(Kind::Unspecified), ImageDescription::HDR_PQ_BT2020, &OutputColorState::SDR);
        assert!(!hdr.is_passthrough());
    }

    #[test]
    fn windows_scrgb_is_composited_never_scanned_out() {
        let hdr_output = OutputColorState::hdr(None, None, None, 203.0, crate::color::SdrTransfer::Gamma22);
        for output in [OutputColorState::SDR, hdr_output] {
            let element = SolidColorRenderElement::new(
                Id::new(),
                Rectangle::from_size((24, 24).into()),
                CommitCounter::default(),
                Color32F::new(1.0, 1.0, 1.0, 1.0),
                Kind::Cursor,
            );
            let scrgb = ColorManaged::new(element, ImageDescription::WINDOWS_SCRGB, &output);
            // Not on a plane (FP16 linear is no framebuffer encoding), and a cursor is no cursor-plane
            // image either.
            assert!(!scrgb.is_passthrough());
            assert_eq!(scrgb.kind(), Kind::Unspecified);
        }
    }
}
