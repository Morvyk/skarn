//! The painter: a [`Frame`] to render elements.
//!
//! Primitives map one to one onto the element types decorations use. Fills are
//! [`SolidPart`]s (a solid colour, no texture); text, icons and glyphs are textures rasterised
//! on the CPU once and kept as [`MemoryRenderBuffer`]s; live pictures are the capture
//! subsystem's textures, drawn as [`SkarnRenderElement::Thumbnail`]s. Everything is tagged sRGB
//! SDR and rounded with a [`CornerClip`], exactly like decorations, so HDR outputs convert it and
//! no shader change is needed.
//!
//! # Damage
//!
//! A fill keeps its element (id and commit counter) for as long as its [`PrimKey`] is laid out,
//! and the counter only moves when its size or colour changes. A texture is cached by what it
//! shows (text, font, colour, width, scale; icon and size; glyph, size and colour), and each
//! primitive draws it from a buffer of its own ([`Painter::buffer`]) that it keeps for as long as
//! it is drawn from the same texture, so the same content is the same element in every frame
//! and no two elements of a frame have one id (the damage tracker follows an element by its id,
//! and with two of one it forgot where the first was: a label that changed left its old picture
//! behind while another label read the same). Laying an unchanged dialog out again and painting
//! it therefore damages nothing. After each paint whatever the frame did not use is dropped.
//!
//! Transparent fills are drawn too: they are the states of widgets that are off, and they keep
//! the element list the same shape whatever the pointer and the keyboard do (the damage tracker
//! damages every element whose place in the list moves; see [`super::widgets`]).
//!
//! # Pixels
//!
//! Rectangles become physical with [`physical_rect`], rounding both corners, as decorations
//! do. Textures are placed on whole physical pixels and drawn 1:1: text is rasterised at the
//! output's scale and padded to a size an element can have at that scale (an element's size
//! is whole logical pixels, so at 1.5 not every pixel width is possible), which keeps it sharp
//! at fractional scales.
//!
//! # Cropping
//!
//! Inside a scroll view every primitive carries the viewport as its clip. A fill is drawn over
//! the visible part of its rectangle; a texture over the visible part of where it is placed,
//! showing the matching part of the texture (`src` scaled by the visible fraction), trimmed to a
//! size an element can have by at most a pixel on the side the viewport cuts. The [`CornerClip`]
//! keeps the whole rectangle, so a tile half scrolled out keeps its rounded corners exactly where
//! they were.
//!
//! # Opacity and offset
//!
//! A panel surface fades and slides as a group ([`PaintCx::opacity`], [`PaintCx::offset`]). The
//! opacity multiplies every fill's colour (a fill's commit moves only when the product does) and
//! is every texture element's alpha, which the texture shader multiplies by. The offset moves
//! every element by whole physical pixels, so a sliding surface keeps its textures 1:1 and its
//! fills seamless, and the damage tracker damages only the old and the new geometry.
//!
//! # Fonts
//!
//! A text's font names a family ([`super::FontFamily`]), resolved by the decorations. The
//! dialogs' [`Painter::elements`] waits for the fonts the first time it draws text, as S1 did;
//! [`Painter::paint`] never waits: while the fonts load it leaves text out and says so
//! ([`Painter::provisional`]), and the owner paints again when they arrive.
//!
//! # Scales
//!
//! A painter keeps what one paint used, so a surface drawn at two scales (the display and a
//! capture at another scale) would rasterise everything again at every paint. [`PainterSet`]
//! keeps one painter per scale.
//!
//! # Icons and pictures
//!
//! Icons are looked up without blocking ([`Decorations::icon_async`]): one the icon loader does
//! not have yet is asked of the `skarn-ui-raster` thread, its square stays empty, and it is looked
//! up again at the next paint (a lookup that is still pending is never cached as a miss). A
//! [`Prim::Image`] of the image store is its GPU texture, filled in bands over frames (02 §5.2):
//! until the picture is complete (or when it is unknown or evicted) its placeholder is drawn.
//! Helper pictures are scaled by the GPU; one drawn below half its size in both directions is
//! drawn from a box-filtered copy the raster thread makes, once it is there. Bundled SVGs are
//! rasterised at the slot's size and drawn 1:1. Whatever is still on its way sets
//! [`Painter::pending`]: the owner paints again next frame.
//!
//! # Shapes
//!
//! A [`Prim::Shape`] is rasterised on this thread by tiny-skia ([`super::shape`]) at the physical
//! size an element of its rectangle has, drawn 1:1, and cached by its [`ShapeKey`]: the shape's
//! numbers quantised to 1/64, so an easing dial rasterises again only when a step is visible, and
//! an unchanged one is the same element (no damage).
//!
//! # Shadows
//!
//! A [`Prim::Shadow`] is no texture: it is a [`ShadowElement`] the GPU draws analytically at any
//! scale (02 §6.2). Like a fill it keeps its element for as long as its key is laid out, and its
//! commit moves only when the shadow itself changes (its box's size, corners, blur or colour, the
//! group opacity included), not when it moves. [`Painter::paint_under`] paints a primitive behind
//! a frame's own: the host's shadow of a whole surface.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use smithay::{
    backend::renderer::{
        element::{
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            Id, Kind,
        },
        utils::CommitCounter,
        Color32F,
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
};
use tracing::warn;

use super::{
    image::{Fit, ImageKey, TextureLookup},
    shape::ShapeKey,
    text::{self, RichText},
    Align, Font, FontFamily, Frame, Prim, PrimKey, Rect, ThumbKey,
};
use crate::{
    backend::render_elements::{ColorManaged, ShadowElement, SkarnRenderElement},
    capture::views::ViewTexture,
    color::{ImageDescription, OutputColorState},
    decor::{
        buttons::{render_glyph, Glyph},
        physical_rect,
        text::FontSpec,
        Decorations, IconLookup, IconSource, Image, Rgba, SolidPart,
    },
    render::{CornerClip, ShadowParams, VulkanRenderer},
};

/// A live picture: the damage-tracked texture, whose logical space is its pixel space (buffer
/// scale 1, upright), and its size in pixels.
#[derive(Clone, Copy, Debug)]
pub struct ThumbImage<'a> {
    pub texture: &'a ViewTexture,
    pub size: Size<i32, Physical>,
}

/// Where the painter finds the pictures of [`Prim::Thumb`]s.
pub trait ThumbSource {
    /// The picture for `key`, or `None` while there is none (the slot shows its placeholder).
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>>;
}

/// No pictures at all: every slot shows its placeholder.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoThumbnails;

impl ThumbSource for NoThumbnails {
    fn thumbnail(&self, _key: ThumbKey) -> Option<ThumbImage<'_>> {
        None
    }
}

/// A rasterised texture and its size in pixels.
///
/// It is the picture, not what draws it: every primitive drawn from it gets a buffer of its own
/// ([`Painter::buffer`]). The damage tracker follows an element by its id, which is its buffer's,
/// so with two elements of one buffer in a frame (two labels that both read "100%", two rows
/// with one icon) it has one place per id to remember: when one of them changes or goes it does
/// not know to redraw where it was, and the old picture stays under the new one.
#[derive(Clone, Debug)]
struct Texture {
    /// The pixels, and what tells this texture from every other (a primitive keeps its buffer for
    /// as long as it is drawn from the same texture).
    image: Arc<Image>,
    token: u64,
    size: Size<i32, Physical>,
    /// Where the box the picture is aligned as begins in it: text holds the ink that lies outside
    /// its advance and line box (an icon glyph wider than its advance), and is drawn that much
    /// further up and left. Zero for everything else.
    origin: Point<i32, Physical>,
    /// The size of that box (the picture's own size unless `origin` says otherwise).
    advance: Size<i32, Physical>,
}

impl Texture {
    fn new(image: &Image) -> Texture {
        static TOKENS: AtomicU64 = AtomicU64::new(0);
        let size = Size::from((image.width as i32, image.height as i32));
        Texture {
            image: Arc::new(image.clone()),
            token: TOKENS.fetch_add(1, Ordering::Relaxed),
            size,
            origin: Point::from((0, 0)),
            advance: size,
        }
    }
}

/// What a text texture depends on: the text, the font size (physical, in 1/64 px), weight and
/// family, the colour, the width available (physical pixels), the output scale (in 1/1000) and
/// the decorations' generation (the families' names).
type TextKey = (String, u32, bool, FontFamily, Rgba, u32, u32, u64);

/// A decoded icon and the source it was decoded from (compared on every use: the key is only
/// a hash of it).
struct CachedIcon {
    source: IconSource,
    texture: Option<Texture>,
}

/// A picture made on the CPU and drawn through a memory buffer: a bundled SVG rasterised at a
/// size with a fit, or a helper picture scaled down to a size (no fit).
type PictureKey = (ImageKey, (u32, u32), Option<Fit>);

/// What a paragraph's texture depends on: a hash of the text (the entry keeps the text itself, to
/// compare), the font size (physical, in 1/64 px), weight and family, the colours, the width
/// (physical pixels), the most lines, the alignment, the output scale (in 1/1000) and the
/// decorations' generation.
type ParagraphKey = (u64, u32, bool, FontFamily, Rgba, Rgba, u32, u16, Align, u32, u64);

/// A paragraph's texture and the text it was drawn from.
struct CachedParagraph {
    text: Arc<RichText>,
    texture: Option<Texture>,
}

/// How a paragraph is drawn: [`Prim::Paragraph`]'s fields but the text and the place.
#[derive(Clone, Copy, Debug)]
struct ParagraphLook {
    font: Font,
    color: Rgba,
    link_color: Rgba,
    max_lines: u16,
    align: Align,
}

/// What a secret's dot depends on: the font size (physical, in 1/64 px), weight and family, the
/// colour, the output scale (in 1/1000) and the decorations' generation; never the secret.
type DotKey = (u32, bool, FontFamily, Rgba, u32, u64);

/// A shadow's element identity: its id, and a commit that moves when the shadow changes.
pub(crate) struct ShadowPart {
    id: Id,
    commit: CommitCounter,
    /// The shadow last drawn, its box relative to the element's geometry.
    shadow: Option<ShadowParams>,
}

impl ShadowPart {
    pub(crate) fn new() -> ShadowPart {
        ShadowPart {
            id: Id::new(),
            commit: CommitCounter::default(),
            shadow: None,
        }
    }

    /// The element drawing `shadow` (its box relative to `geometry`) over `geometry`.
    pub(crate) fn element(&mut self, geometry: Rectangle<i32, Physical>, shadow: ShadowParams) -> ShadowElement {
        if self.shadow != Some(shadow) {
            self.shadow = Some(shadow);
            self.commit.increment();
        }
        ShadowElement::new(self.id.clone(), self.commit, geometry, shadow)
    }
}

/// Turns frames into render elements, keeping every element's identity from one paint to the
/// next (see the module documentation). One painter paints one frame at a time: what a paint
/// does not use is dropped.
#[derive(Default)]
pub struct Painter {
    solids: HashMap<PrimKey, SolidPart>,
    /// The buffer each texture primitive draws from, and the texture ([`Texture::token`]) it was
    /// made of.
    buffers: HashMap<PrimKey, (u64, MemoryRenderBuffer)>,
    /// Text textures (`None`: nothing could be drawn, cached too).
    texts: HashMap<TextKey, Option<Texture>>,
    /// Icons by (hash of the source, size in pixels, decorations generation).
    icons: HashMap<(u64, u32, u64), CachedIcon>,
    /// Glyphs by (glyph, size in pixels, colour).
    glyphs: HashMap<(Glyph, u32, Rgba), Texture>,
    /// Rasterised SVGs and downscaled pictures.
    pictures: HashMap<PictureKey, Texture>,
    /// Paragraph textures (`None`: nothing could be drawn, cached too).
    paragraphs: HashMap<ParagraphKey, CachedParagraph>,
    /// Rows of a secret's dots by their look, how many and the width they fit in (`None`: the font draws none, cached
    /// too).
    dots: HashMap<(DotKey, u16, i32), Option<Texture>>,
    /// Rasterised shapes (`None`: too large to draw, cached too).
    shapes: HashMap<ShapeKey, Option<Texture>>,
    /// Shadows by key.
    shadows: HashMap<PrimKey, ShadowPart>,
    /// The last paint left text out because the fonts were loading.
    provisional: bool,
    /// The last paint left an icon or a picture out that is on its way.
    pending: bool,
}

/// Where and how a frame is painted: the surface's place on the output and its group opacity
/// and slide, the output's scale and colour state, and what the painter draws with.
pub struct PaintCx<'a> {
    /// The frame's top-left corner, logical, relative to the output.
    pub origin: Point<i32, Logical>,
    /// An animated slide added to `origin`, rounded to whole physical pixels.
    pub offset: Point<f64, Logical>,
    /// The group opacity, 0 ..= 1 (fades).
    pub opacity: f32,
    pub scale: Scale<f64>,
    pub renderer: &'a mut VulkanRenderer,
    /// Fonts, icons and the text renderer.
    pub deco: &'a mut Decorations,
    /// The pictures of [`Prim::Thumb`]s.
    pub thumbs: &'a dyn ThumbSource,
    pub output_color: &'a OutputColorState,
}

impl std::fmt::Debug for Painter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Painter")
            .field("solids", &self.solids.len())
            .field("buffers", &self.buffers.len())
            .field("texts", &self.texts.len())
            .field("icons", &self.icons.len())
            .field("glyphs", &self.glyphs.len())
            .field("pictures", &self.pictures.len())
            .field("paragraphs", &self.paragraphs.len())
            .field("dots", &self.dots.len())
            .field("shapes", &self.shapes.len())
            .field("shadows", &self.shadows.len())
            .field("provisional", &self.provisional)
            .field("pending", &self.pending)
            .finish()
    }
}

/// What one paint used, for the sweep afterwards.
#[derive(Default)]
struct Used {
    solids: HashSet<PrimKey>,
    buffers: HashSet<PrimKey>,
    texts: HashSet<TextKey>,
    icons: HashSet<(u64, u32, u64)>,
    glyphs: HashSet<(Glyph, u32, Rgba)>,
    pictures: HashSet<PictureKey>,
    paragraphs: HashSet<ParagraphKey>,
    dots: HashSet<(DotKey, u16, i32)>,
    shapes: HashSet<ShapeKey>,
    shadows: HashSet<PrimKey>,
}

impl Painter {
    /// A painter with empty caches.
    pub fn new() -> Painter {
        Painter::default()
    }

    /// The render elements of `frame` with the card's top-left corner at `origin` (logical,
    /// relative to the output), front to back, for an output at `scale` in the colour state
    /// `output_color`. Pictures come from `thumbs`; fonts, icons and the text renderer from
    /// `deco`. The dialogs' way in: it waits for the fonts the first time a frame has text, as
    /// S1 always did, and draws opaque and in place.
    #[allow(clippy::too_many_arguments)]
    pub fn elements(
        &mut self,
        frame: &Frame,
        origin: Point<i32, Logical>,
        scale: Scale<f64>,
        renderer: &mut VulkanRenderer,
        deco: &mut Decorations,
        thumbs: &dyn ThumbSource,
        output_color: &OutputColorState,
    ) -> Vec<SkarnRenderElement> {
        if frame
            .prims
            .iter()
            .any(|prim| matches!(prim, Prim::Text { .. } | Prim::Paragraph { .. } | Prim::Dots { .. }))
        {
            // Loads the fonts if they are not yet: `paint` itself never waits.
            deco.text_renderer();
        }
        self.paint(
            frame,
            &mut PaintCx {
                origin,
                offset: Point::default(),
                opacity: 1.0,
                scale,
                renderer,
                deco,
                thumbs,
                output_color,
            },
        )
    }

    /// Whether the last paint left text out because the fonts were loading: the surface is to be
    /// laid out and painted again when they arrive.
    // Read by the panel's host (KIT.7).
    #[allow(dead_code)]
    pub fn provisional(&self) -> bool {
        self.provisional
    }

    /// Whether the last paint left out an icon or a picture that is on its way (looked up on the
    /// raster thread, or a texture being uploaded band by band): the surface is to be painted
    /// again next frame.
    // Read by the panel's host (KIT.7).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn pending(&self) -> bool {
        self.pending
    }

    /// The render elements of `frame` painted as `cx` says, front to back.
    pub fn paint(&mut self, frame: &Frame, cx: &mut PaintCx<'_>) -> Vec<SkarnRenderElement> {
        self.paint_under(None, frame, cx)
    }

    /// The render elements of `frame` painted as `cx` says, front to back, with `under` (in the
    /// frame's coordinates) behind all of them: the host's shadow of the whole surface, which is
    /// the host's and not the frame's.
    pub fn paint_under(
        &mut self,
        under: Option<&Prim>,
        frame: &Frame,
        cx: &mut PaintCx<'_>,
    ) -> Vec<SkarnRenderElement> {
        let (origin, scale, output_color) = (cx.origin, cx.scale, cx.output_color);
        let sf = scale.x.max(0.1);
        let opacity = cx.opacity.clamp(0.0, 1.0);
        let alpha = (opacity < 1.0).then_some(opacity);
        let shift = physical_shift(cx.offset, sf);
        let physical = |rect: Rect| moved(physical_rect(origin, rect, scale), shift);
        let mut used = Used::default();
        self.provisional = false;
        self.pending = false;
        let mut elements = Vec::with_capacity(frame.prims.len());
        let texture = |element: MemoryRenderBufferRenderElement<VulkanRenderer>| {
            SkarnRenderElement::Texture(ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color))
        };
        for prim in under.into_iter().chain(&frame.prims) {
            let clip = prim.clip().map(physical);
            let prim_key = prim.key();
            match prim {
                Prim::Fill {
                    key,
                    rect,
                    color,
                    radii,
                    ..
                } => {
                    let visible = match prim.clip() {
                        Some(clip) => match rect.intersection(clip) {
                            Some(visible) => visible,
                            None => continue,
                        },
                        None => *rect,
                    };
                    // Two fills with one key would fight over one element, and damage it on every
                    // paint.
                    let unique = used.solids.insert(*key);
                    debug_assert!(unique, "two fills share the key {key:?}");
                    if !unique {
                        warn!(?key, "two fills of a dialog share a key");
                    }
                    let part = self.solid(*key, visible.size, *color, opacity);
                    let corner = corner_clip(physical(*rect), radii, sf);
                    elements.push(SkarnRenderElement::Solid(
                        ColorManaged::new(
                            part.element_at(physical(visible)),
                            ImageDescription::SDR_SRGB,
                            output_color,
                        )
                        .with_corner(corner),
                    ));
                }
                Prim::Text {
                    rect,
                    text,
                    font,
                    color,
                    align,
                    ..
                } => {
                    let area = physical(*rect);
                    let Some(rendered) = self.text(cx.deco, text, *font, *color, area.size.w, sf, &mut used) else {
                        continue;
                    };
                    let (dest, logical) = text_box(area, &rendered, *align, sf);
                    if let Some(placement) = place(dest, logical, rendered.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &rendered, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a dialog's text: {err}"),
                        }
                    }
                }
                Prim::Icon { rect, source, .. } => {
                    let (area, logical) = square(origin, *rect, scale);
                    let area = moved(area, shift);
                    let Some(icon) = self.icon(cx.deco, source, area.size.w as u32, &mut used) else {
                        continue;
                    };
                    if let Some(placement) = place(area, logical, icon.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &icon, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a dialog's icon: {err}"),
                        }
                    }
                }
                Prim::Glyph { rect, glyph, color, .. } => {
                    let (area, logical) = square(origin, *rect, scale);
                    let area = moved(area, shift);
                    let glyph = self.glyph(*glyph, area.size.w as u32, *color, &mut used);
                    if let Some(placement) = place(area, logical, glyph.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &glyph, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a dialog's glyph: {err}"),
                        }
                    }
                }
                Prim::Thumb {
                    rect,
                    source,
                    radii,
                    placeholder,
                    color,
                    ..
                } => {
                    let slot = physical(*rect);
                    let Some(picture) = cx.thumbs.thumbnail(*source) else {
                        // No picture yet: the placeholder, 40 % of the slot (at most 48 px).
                        let side = ((rect.size.w.min(rect.size.h) as f64 * 0.4).round() as i32).min(48);
                        let r = super::centred(*rect, (side, side).into());
                        let (area, logical) = square(origin, r, scale);
                        let area = moved(area, shift);
                        let glyph = self.glyph(*placeholder, area.size.w as u32, *color, &mut used);
                        if let Some(placement) = place(area, logical, glyph.size, clip, sf) {
                            let buffer = self.buffer(prim_key, &glyph, &mut used);
                            match placement.memory_element(cx.renderer, &buffer, alpha) {
                                Ok(element) => elements.push(texture(element)),
                                Err(err) => warn!("cannot draw a thumbnail placeholder: {err}"),
                            }
                        }
                        continue;
                    };
                    let dest = fit_picture(slot, picture.size, sf);
                    let logical = logical_for(dest.size, sf);
                    if let Some(placement) = place(dest, logical, picture.size, clip, sf) {
                        let element = picture.texture.element(
                            placement.location.to_f64(),
                            alpha,
                            Some(placement.src),
                            Some(placement.size),
                        );
                        elements.push(SkarnRenderElement::Thumbnail(
                            ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color)
                                .with_corner(corner_clip(dest, radii, sf)),
                        ));
                    }
                }
                Prim::Image {
                    key,
                    rect,
                    image,
                    fit,
                    radii,
                    round,
                    opacity: own,
                    placeholder,
                    clip: logical_clip,
                } => {
                    let opacity = opacity * f32::from(*own) / 255.0;
                    let alpha = (opacity < 1.0).then_some(opacity);
                    // The slot, with a size an element can have, and where the picture is cut:
                    // the scroll viewport and the round clip.
                    let at = physical(*rect).loc;
                    let slot = Rectangle::new(
                        at,
                        (physical_len(rect.size.w, sf), physical_len(rect.size.h, sf)).into(),
                    );
                    let cut = match (clip, round.map(|round| physical(round.rect))) {
                        (Some(a), Some(b)) => Some(a.intersection(b).unwrap_or_default()),
                        (a, b) => a.or(b),
                    };
                    if cut.is_some_and(|cut| cut.is_empty()) {
                        continue;
                    }
                    let corner = |dest: Rectangle<i32, Physical>| match round {
                        Some(round) => corner_clip(physical(round.rect), &round.radii, sf),
                        None => corner_clip(dest, radii, sf),
                    };
                    let placeholder_fill =
                        |painter: &mut Painter, elements: &mut Vec<SkarnRenderElement>, used: &mut Used| {
                            let Some(colour) = placeholder else {
                                return;
                            };
                            let mut visible = *rect;
                            for cut in [*logical_clip, round.map(|round| round.rect)].into_iter().flatten() {
                                match visible.intersection(cut) {
                                    Some(inside) => visible = inside,
                                    None => return,
                                }
                            }
                            if !used.solids.insert(*key) {
                                warn!(?key, "a picture shares its key with a fill");
                            }
                            let part = painter.solid(*key, visible.size, *colour, opacity);
                            elements.push(SkarnRenderElement::Solid(
                                ColorManaged::new(
                                    part.element_at(physical(visible)),
                                    ImageDescription::SDR_SRGB,
                                    output_color,
                                )
                                .with_corner(corner(physical(*rect))),
                            ));
                        };
                    if cx.deco.images().svg(*image).is_some() {
                        // A bundled SVG: rasterised at the slot's size with its fit, drawn 1:1.
                        let size = (slot.size.w.max(1) as u32, slot.size.h.max(1) as u32);
                        let picture = match cx.deco.svg_image(*image, size, *fit) {
                            IconLookup::Ready(picture) => picture,
                            IconLookup::Pending => {
                                self.pending = true;
                                placeholder_fill(self, &mut elements, &mut used);
                                continue;
                            }
                            IconLookup::Missing => {
                                placeholder_fill(self, &mut elements, &mut used);
                                continue;
                            }
                        };
                        let texture = self.picture((*image, size, Some(*fit)), &picture, &mut used);
                        if let Some(placement) = place(slot, rect.size, texture.size, cut, sf) {
                            let buffer = self.buffer(prim_key, &texture, &mut used);
                            match placement.memory_element(cx.renderer, &buffer, alpha) {
                                Ok(element) => elements.push(texture_corner(element, corner(slot), output_color)),
                                Err(err) => warn!("cannot draw a picture: {err}"),
                            }
                        }
                        continue;
                    }
                    let gpu = match cx.deco.images_mut().texture(*image, cx.renderer) {
                        TextureLookup::Ready(gpu) => gpu,
                        TextureLookup::Uploading => {
                            self.pending = true;
                            placeholder_fill(self, &mut elements, &mut used);
                            continue;
                        }
                        TextureLookup::Missing => {
                            placeholder_fill(self, &mut elements, &mut used);
                            continue;
                        }
                    };
                    let (dest, logical, src) = fit_image(slot, rect.size, gpu.size, *fit, sf);
                    // Drawn below half its size both ways: from a box-filtered copy, once made.
                    let factor = (
                        f64::from(dest.size.w) / src.size.w.max(1.0),
                        f64::from(dest.size.h) / src.size.h.max(1.0),
                    );
                    if factor.0 < 0.5 && factor.1 < 0.5 {
                        let to = (
                            (f64::from(gpu.size.w) * factor.0).round().max(1.0) as u32,
                            (f64::from(gpu.size.h) * factor.1).round().max(1.0) as u32,
                        );
                        let small = match cx.deco.downscaled_image(*image, to) {
                            IconLookup::Ready(small) => Some(small),
                            IconLookup::Pending => {
                                self.pending = true;
                                None
                            }
                            IconLookup::Missing => None,
                        };
                        if let Some(small) = small {
                            let texture = self.picture((*image, to, None), &small, &mut used);
                            let ratio = (
                                f64::from(texture.size.w) / f64::from(gpu.size.w),
                                f64::from(texture.size.h) / f64::from(gpu.size.h),
                            );
                            let src = Rectangle::new(
                                (src.loc.x * ratio.0, src.loc.y * ratio.1).into(),
                                (src.size.w * ratio.0, src.size.h * ratio.1).into(),
                            );
                            if let Some(placement) = place_src(dest, logical, src, cut, sf) {
                                let buffer = self.buffer(prim_key, &texture, &mut used);
                                match placement.memory_element(cx.renderer, &buffer, alpha) {
                                    Ok(element) => elements.push(texture_corner(element, corner(dest), output_color)),
                                    Err(err) => warn!("cannot draw a picture: {err}"),
                                }
                            }
                            continue;
                        }
                    }
                    if let Some(placement) = place_src(dest, logical, src, cut, sf) {
                        let element = gpu.element(placement.location.to_f64(), alpha, placement.src, placement.size);
                        elements.push(SkarnRenderElement::Thumbnail(
                            ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color)
                                .with_corner(corner(dest)),
                        ));
                    }
                }
                Prim::Paragraph {
                    rect,
                    text,
                    font,
                    color,
                    link_color,
                    max_lines,
                    align,
                    ..
                } => {
                    let area = physical(*rect);
                    let look = ParagraphLook {
                        font: *font,
                        color: *color,
                        link_color: *link_color,
                        max_lines: *max_lines,
                        align: *align,
                    };
                    let Some(rendered) = self.paragraph(cx.deco, text, look, area.size, sf, &mut used) else {
                        continue;
                    };
                    // Top-aligned; the texture is the rectangle's width (the lines are aligned in it).
                    let (logical, size) = fit_up(rendered.size, sf);
                    if let Some(placement) = place(Rectangle::new(area.loc, size), logical, rendered.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &rendered, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a paragraph: {err}"),
                        }
                    }
                }
                Prim::Dots {
                    rect,
                    len,
                    font,
                    color,
                    align,
                    ..
                } => {
                    let area = physical(*rect);
                    let count = (*len).min(text::MAX_DOTS);
                    let Some(row) = self.dots(cx.deco, *font, *color, count, area.size.w, sf, &mut used) else {
                        continue;
                    };
                    let (logical, size) = fit_up(row.size, sf);
                    let dest = align_in(area, size, *align);
                    if let Some(placement) = place(dest, logical, row.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &row, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a secret's dots: {err}"),
                        }
                    }
                }
                Prim::Shape { rect, shape, .. } => {
                    // The texture covers the rectangle at the size an element of it has, 1:1.
                    let slot = Rectangle::new(
                        physical(*rect).loc,
                        (physical_len(rect.size.w, sf), physical_len(rect.size.h, sf)).into(),
                    );
                    let key = ShapeKey::new(shape, rect.size, slot.size);
                    let Some(drawn) = self.shape(key, &mut used) else {
                        continue;
                    };
                    if let Some(placement) = place(slot, rect.size, drawn.size, clip, sf) {
                        let buffer = self.buffer(prim_key, &drawn, &mut used);
                        match placement.memory_element(cx.renderer, &buffer, alpha) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a shape: {err}"),
                        }
                    }
                }
                Prim::Shadow {
                    key,
                    rect,
                    radii,
                    blur,
                    spread,
                    offset,
                    color,
                    hole,
                    ..
                } => {
                    let unique = used.shadows.insert(*key);
                    debug_assert!(unique, "two shadows share the key {key:?}");
                    if !unique {
                        warn!(?key, "two shadows of a frame share a key");
                    }
                    let Some((geometry, shadow)) =
                        shadow_geometry(physical(*rect), *radii, *blur, *spread, *offset, sf, clip, *hole)
                    else {
                        continue;
                    };
                    let shadow = ShadowParams {
                        color: faded_premultiplied(*color, opacity),
                        ..shadow
                    };
                    let part = self.shadows.entry(*key).or_insert_with(ShadowPart::new);
                    elements.push(SkarnRenderElement::Shadow(ColorManaged::new(
                        part.element(geometry, shadow),
                        ImageDescription::SDR_SRGB,
                        output_color,
                    )));
                }
            }
        }
        self.sweep(&used);
        elements.reverse();
        elements
    }

    /// The buffer primitive `key` draws `texture` from: its own, kept for as long as it is drawn
    /// from the same texture, so that its element keeps its identity from paint to paint and no
    /// other element shares it (see [`Texture`]).
    fn buffer(&mut self, key: PrimKey, texture: &Texture, used: &mut Used) -> MemoryRenderBuffer {
        used.buffers.insert(key);
        match self.buffers.get(&key) {
            Some((token, buffer)) if *token == texture.token => buffer.clone(),
            _ => {
                let buffer = texture.image.to_memory_buffer(1);
                self.buffers.insert(key, (texture.token, buffer.clone()));
                buffer
            }
        }
    }

    /// The fill of `key`, `size` logical pixels of `color` at group opacity `opacity`: its commit
    /// moves only when the size or the colour drawn changes.
    fn solid(&mut self, key: PrimKey, size: Size<i32, Logical>, color: Rgba, opacity: f32) -> &SolidPart {
        let part = self.solids.entry(key).or_insert_with(SolidPart::new);
        part.update(size, faded_premultiplied(color, opacity));
        part
    }

    /// The texture of `text` in `font` and `color`, at most `max_width` pixels wide, at output
    /// scale `sf`.
    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        deco: &mut Decorations,
        text: &str,
        font: Font,
        color: Rgba,
        max_width: i32,
        sf: f64,
        used: &mut Used,
    ) -> Option<Texture> {
        if max_width <= 0 {
            return None;
        }
        let size_px = font.size * sf as f32;
        let key: TextKey = (
            text.to_owned(),
            (size_px * 64.0).round() as u32,
            font.bold,
            font.family,
            color,
            max_width as u32,
            (sf * 1000.0).round() as u32,
            deco.generation(),
        );
        if let Some(cached) = self.texts.get(&key) {
            let cached = cached.clone();
            used.texts.insert(key);
            return cached;
        }
        if !deco.text_ready() {
            // Loading (never waited for here): drawn when the fonts are there, nothing cached.
            self.provisional = true;
            return None;
        }
        let spec = FontSpec {
            family: deco.family_name(font.family),
            size_px,
            bold: font.bold,
        };
        let rendered = deco
            .text_renderer()
            .and_then(|renderer| renderer.render_inked(text, &spec, max_width as u32, color))
            .map(|line| {
                // Padded to a size an element can have at this scale, so it is drawn 1:1.
                let (_, size) = fit_up(Size::from((line.image.width as i32, line.image.height as i32)), sf);
                let mut texture = Texture::new(&pad(&line.image, size));
                texture.origin = Point::from(line.origin);
                texture.advance = Size::from((line.advance.0 as i32, line.advance.1 as i32));
                texture
            });
        self.texts.insert(key.clone(), rendered.clone());
        used.texts.insert(key);
        rendered
    }

    /// The texture of the paragraph `text` drawn as `look` says in a rectangle of `area` pixels at
    /// output scale `sf`: as wide as the rectangle, as many lines as `look` and the rectangle
    /// allow (at least one).
    fn paragraph(
        &mut self,
        deco: &mut Decorations,
        text: &Arc<RichText>,
        look: ParagraphLook,
        area: Size<i32, Physical>,
        sf: f64,
        used: &mut Used,
    ) -> Option<Texture> {
        if area.w <= 0 || area.h <= 0 {
            return None;
        }
        let size_px = look.font.size * sf as f32;
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let key: ParagraphKey = (
            hasher.finish(),
            (size_px * 64.0).round() as u32,
            look.font.bold,
            look.font.family,
            look.color,
            look.link_color,
            area.w as u32,
            look.max_lines,
            look.align,
            (sf * 1000.0).round() as u32,
            deco.generation(),
        );
        if let Some(cached) = self.paragraphs.get(&key) {
            if Arc::ptr_eq(&cached.text, text) || cached.text == *text {
                used.paragraphs.insert(key);
                return cached.texture.clone();
            }
        }
        if !deco.text_ready() {
            // Loading (never waited for here): drawn when the fonts are there, nothing cached.
            self.provisional = true;
            return None;
        }
        let spec = FontSpec {
            family: deco.family_name(look.font.family),
            size_px,
            bold: look.font.bold,
        };
        let rendered = deco.text_renderer().and_then(|renderer| {
            // No more lines than the rectangle holds: the layout reserved its lines at scale 1.
            let fit = (area.h as u32 / renderer.line_height(&spec)).clamp(1, u32::from(u16::MAX)) as u16;
            let paragraph = renderer.render_paragraph(
                text,
                &spec,
                area.w as u32,
                look.max_lines.min(fit),
                look.color,
                look.link_color,
                look.align,
            )?;
            let image = paragraph.image?;
            // Padded to a size an element can have at this scale, so it is drawn 1:1.
            let (_, size) = fit_up(Size::from((image.width as i32, image.height as i32)), sf);
            Some(Texture::new(&pad(&image, size)))
        });
        self.paragraphs.insert(
            key,
            CachedParagraph {
                text: Arc::clone(text),
                texture: rendered.clone(),
            },
        );
        used.paragraphs.insert(key);
        rendered
    }

    /// The texture of a row of `count` dots in `font` and `color` at output scale `sf`, as many
    /// of them as fit in `max_width` pixels: made from the count only, never from the secret.
    /// One element for the row: a dot an element would move every element after it in the list
    /// whenever one is typed, and the damage tracker damages an element whose place moves.
    #[allow(clippy::too_many_arguments)]
    fn dots(
        &mut self,
        deco: &mut Decorations,
        font: Font,
        color: Rgba,
        count: u16,
        max_width: i32,
        sf: f64,
        used: &mut Used,
    ) -> Option<Texture> {
        if count == 0 || max_width <= 0 {
            return None;
        }
        let size_px = font.size * sf as f32;
        let look: DotKey = (
            (size_px * 64.0).round() as u32,
            font.bold,
            font.family,
            color,
            (sf * 1000.0).round() as u32,
            deco.generation(),
        );
        // Keyed by the width too: a narrower field shows fewer.
        let key = (look, count, max_width);
        if let Some(cached) = self.dots.get(&key) {
            let cached = cached.clone();
            used.dots.insert(key);
            return cached;
        }
        if !deco.text_ready() {
            // Loading (never waited for here): drawn when the fonts are there, nothing cached.
            self.provisional = true;
            return None;
        }
        let spec = FontSpec {
            family: deco.family_name(font.family),
            size_px,
            bold: font.bold,
        };
        let renderer = deco.text_renderer()?;
        let mut count = count;
        let row = loop {
            let row = renderer.render(&text::DOT.repeat(usize::from(count)), &spec, u32::MAX, color);
            match row {
                Some(image) if image.width as i32 > max_width && count > 1 => {
                    // As many as fit, found from the dots' advance.
                    let fit = (i64::from(count) * i64::from(max_width) / i64::from(image.width)) as u16;
                    count = fit.clamp(1, count - 1);
                }
                Some(image) if image.width as i32 > max_width => break None,
                row => break row,
            }
        };
        let row = row.map(|image| {
            // Padded to a size an element can have at this scale, so it is drawn 1:1.
            let (_, size) = fit_up(Size::from((image.width as i32, image.height as i32)), sf);
            Texture::new(&pad(&image, size))
        });
        self.dots.insert(key, row.clone());
        used.dots.insert(key);
        row
    }

    /// The texture of the shape `key`: rasterised once and kept while it is drawn, so an unchanged
    /// shape damages nothing and an animated one rasterises again only when its key changes.
    fn shape(&mut self, key: ShapeKey, used: &mut Used) -> Option<Texture> {
        used.shapes.insert(key);
        self.shapes
            .entry(key)
            .or_insert_with(|| {
                let image = key.rasterise();
                if image.is_none() && !key.size().is_empty() {
                    warn!(size = ?key.size(), "a shape too large to draw");
                }
                image.map(|image| Texture::new(&image))
            })
            .clone()
    }

    /// The texture of the icon `source` for a slot of `size_px` pixels.
    fn icon(&mut self, deco: &mut Decorations, source: &IconSource, size_px: u32, used: &mut Used) -> Option<Texture> {
        let key = (icon_hash(source), size_px, deco.generation());
        if let Some(cached) = self.icons.get(&key).filter(|cached| cached.source == *source) {
            used.icons.insert(key);
            return cached.texture.clone();
        }
        let texture = match deco.icon_async(source, size_px) {
            IconLookup::Ready(image) if !image.is_empty() => Some(Texture::new(&squared(&image))),
            IconLookup::Ready(_) | IconLookup::Missing => None,
            // On its way from the raster thread: nothing cached, asked again next paint.
            IconLookup::Pending => {
                self.pending = true;
                return None;
            }
        };
        used.icons.insert(key);
        self.icons.insert(
            key,
            CachedIcon {
                source: source.clone(),
                texture: texture.clone(),
            },
        );
        texture
    }

    /// The texture of `glyph` in `color`, `size_px` pixels square.
    fn glyph(&mut self, glyph: Glyph, size_px: u32, color: Rgba, used: &mut Used) -> Texture {
        let key = (glyph, size_px, color);
        used.glyphs.insert(key);
        self.glyphs
            .entry(key)
            .or_insert_with(|| {
                // Strokes a fourteenth of the box (at least 1.25 px, so small glyphs stay
                // solid), with room for half a stroke and the antialiased pixel around the
                // glyph so nothing is cut at the texture's edge.
                let stroke = (size_px as f32 / 14.0).max(1.25);
                let glyph_px = (size_px as f32 - stroke.ceil() - 1.0).max(1.0) as u32;
                Texture::new(&render_glyph(glyph, size_px, glyph_px, stroke, color))
            })
            .clone()
    }

    /// The texture of `picture`, a CPU-made picture of `key` (see [`PictureKey`]): made once
    /// and kept while it is drawn, so an unchanged picture damages nothing.
    fn picture(&mut self, key: PictureKey, picture: &Image, used: &mut Used) -> Texture {
        used.pictures.insert(key);
        self.pictures
            .entry(key)
            .or_insert_with(|| Texture::new(picture))
            .clone()
    }

    /// Drops everything the last paint did not use.
    fn sweep(&mut self, used: &Used) {
        self.solids.retain(|key, _| used.solids.contains(key));
        self.buffers.retain(|key, _| used.buffers.contains(key));
        self.texts.retain(|key, _| used.texts.contains(key));
        self.icons.retain(|key, _| used.icons.contains(key));
        self.glyphs.retain(|key, _| used.glyphs.contains(key));
        self.pictures.retain(|key, _| used.pictures.contains(key));
        self.paragraphs.retain(|key, _| used.paragraphs.contains(key));
        self.dots.retain(|key, _| used.dots.contains(key));
        self.shapes.retain(|key, _| used.shapes.contains(key));
        self.shadows.retain(|key, _| used.shadows.contains(key));
    }
}

/// A memory texture element rounded by `corner`, tagged sRGB SDR.
fn texture_corner(
    element: MemoryRenderBufferRenderElement<VulkanRenderer>,
    corner: Option<CornerClip>,
    output_color: &OutputColorState,
) -> SkarnRenderElement {
    SkarnRenderElement::Texture(
        ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color).with_corner(corner),
    )
}

/// A picture of `size` pixels in `slot` (physical, whose logical size is `logical`) as `fit`
/// says: where it is drawn (physical, a size an element can have), its logical size and the part
/// of the picture shown (its pixels). Cover crops the picture's middle to the slot's shape;
/// Contain fits it inside, centred; Stretch fills the slot with all of it.
fn fit_image(
    slot: Rectangle<i32, Physical>,
    logical: Size<i32, Logical>,
    size: Size<i32, Physical>,
    fit: Fit,
    sf: f64,
) -> (Rectangle<i32, Physical>, Size<i32, Logical>, Rectangle<f64, Logical>) {
    let (w, h) = (f64::from(size.w.max(1)), f64::from(size.h.max(1)));
    let full = Rectangle::from_size((w, h).into());
    match fit {
        Fit::Stretch => (slot, logical, full),
        Fit::Contain => {
            let dest = fit_picture(slot, size, sf);
            (dest, logical_for(dest.size, sf), full)
        }
        Fit::Cover => {
            let scale = (f64::from(slot.size.w.max(1)) / w).max(f64::from(slot.size.h.max(1)) / h);
            let shown = Size::from((
                (f64::from(slot.size.w) / scale).min(w),
                (f64::from(slot.size.h) / scale).min(h),
            ));
            let src = Rectangle::new(((w - shown.w) / 2.0, (h - shown.h) / 2.0).into(), shown);
            (slot, logical, src)
        }
    }
}

/// A hash of an icon source: its names and the identity of its pixel buffers (the loader and
/// the toplevel icon protocol hand out shared images, and the cache entry keeps them alive,
/// so an address is not reused while the entry exists).
fn icon_hash(source: &IconSource) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.name.hash(&mut hasher);
    source.app_id.hash(&mut hasher);
    source.sandbox_app_id.hash(&mut hasher);
    source.x11_class.hash(&mut hasher);
    source.fallback.hash(&mut hasher);
    for (size, image) in source.buffers.iter().chain(&source.x11) {
        size.hash(&mut hasher);
        (Arc::as_ptr(image) as usize).hash(&mut hasher);
    }
    hasher.finish()
}

/// Where a shadow of the card at `card` (physical) is drawn at scale `sf`, cut to `clip`, and the
/// shadow (transparent; its box relative to that place): the box is the card grown by `spread`
/// and moved by `offset`, its corners grown with it, and the shadow reaches 3σ past it. `None`
/// when there is no box or nothing of it shows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shadow_geometry(
    card: Rectangle<i32, Physical>,
    radii: [f32; 4],
    blur: f32,
    spread: i32,
    offset: (i32, i32),
    sf: f64,
    clip: Option<Rectangle<i32, Physical>>,
    hole: Option<f32>,
) -> Option<(Rectangle<i32, Physical>, ShadowParams)> {
    let px = |v: f64| (v * sf).round() as i32;
    let grow = px(f64::from(spread));
    let (w, h) = (card.size.w + 2 * grow, card.size.h + 2 * grow);
    if w <= 0 || h <= 0 {
        return None;
    }
    let boxed = Rectangle::new(
        card.loc + Point::from((px(f64::from(offset.0)) - grow, px(f64::from(offset.1)) - grow)),
        (w, h).into(),
    );
    let sigma = if blur.is_finite() {
        (f64::from(blur.max(0.0)) * sf) as f32
    } else {
        0.0
    };
    let reach = ShadowParams::reach(sigma);
    let whole = Rectangle::new(
        boxed.loc - Point::from((reach, reach)),
        (boxed.size.w + 2 * reach, boxed.size.h + 2 * reach).into(),
    );
    let geometry = match clip {
        Some(clip) => whole.intersection(clip)?,
        None => whole,
    };
    if geometry.is_empty() {
        return None;
    }
    let radii = radii.map(|radius| {
        let radius = if radius.is_finite() { radius.max(0.0) } else { 0.0 };
        if radius > 0.0 {
            ((f64::from(radius) * sf) as f32 + grow as f32).max(0.0)
        } else {
            0.0
        }
    });
    // The card itself, where a surface's own shadow is not drawn: its corner as the card's.
    let hole = hole.map(|radius| {
        let radius = if radius.is_finite() { radius.max(0.0) } else { 0.0 };
        (Rectangle::new(card.loc - geometry.loc, card.size), (f64::from(radius) * sf) as f32)
    });
    let shadow = ShadowParams {
        rect: Rectangle::new(boxed.loc - geometry.loc, boxed.size),
        radii,
        sigma,
        color: Color32F::TRANSPARENT,
        hole,
    };
    Some((geometry, shadow))
}

/// `offset` (logical) in whole physical pixels at scale `sf`.
fn physical_shift(offset: Point<f64, Logical>, sf: f64) -> Point<i32, Physical> {
    let finite = |v: f64| if v.is_finite() { v } else { 0.0 };
    Point::from((
        (finite(offset.x) * sf).round() as i32,
        (finite(offset.y) * sf).round() as i32,
    ))
}

/// `rect` moved by `shift`.
fn moved(rect: Rectangle<i32, Physical>, shift: Point<i32, Physical>) -> Rectangle<i32, Physical> {
    Rectangle::new(rect.loc + shift, rect.size)
}

/// `color` drawn at group opacity `opacity`, premultiplied as fills are.
pub(crate) fn faded_premultiplied(color: Rgba, opacity: f32) -> Color32F {
    let color = color.to_color32f();
    if opacity >= 1.0 {
        return color;
    }
    let o = opacity.max(0.0);
    Color32F::new(color.r() * o, color.g() * o, color.b() * o, color.a() * o)
}

/// The painters of one surface, one per scale it is drawn at (at most [`PainterSet::MAX`]): the
/// display paints at the output's scale, and a capture at another scale (a thumbnail of the
/// output, a scaled screencast) gets its own painter instead of making the display's rasterise
/// everything again on every frame.
// The panel's host keeps one per surface (KIT.7).
#[allow(dead_code)]
#[derive(Debug, Default)]
pub struct PainterSet {
    /// (scale in 1/1000, last used, painter), in no order.
    painters: Vec<(u32, Duration, Painter)>,
}

#[allow(dead_code)]
impl PainterSet {
    /// The most scales a surface keeps painters for.
    pub const MAX: usize = 3;
    /// A painter unused for this long is dropped, with its textures.
    pub const IDLE: Duration = Duration::from_secs(10);

    /// An empty set.
    pub fn new() -> PainterSet {
        PainterSet::default()
    }

    /// The painter for `scale` at monotonic time `now`, made if there is none. Painters unused
    /// for [`PainterSet::IDLE`] are dropped first, and with [`PainterSet::MAX`] scales in use the
    /// one used longest ago makes room.
    pub fn painter(&mut self, scale: f64, now: Duration) -> &mut Painter {
        let key = (scale.max(0.0) * 1000.0).round() as u32;
        self.painters
            .retain(|(other, used, _)| *other == key || now.saturating_sub(*used) < Self::IDLE);
        let index = match self.painters.iter().position(|(other, ..)| *other == key) {
            Some(index) => index,
            None => {
                if self.painters.len() >= Self::MAX {
                    let oldest = (0..self.painters.len())
                        .min_by_key(|&i| self.painters[i].1)
                        .expect("the set is full");
                    self.painters.swap_remove(oldest);
                }
                self.painters.push((key, now, Painter::new()));
                self.painters.len() - 1
            }
        };
        let entry = &mut self.painters[index];
        entry.1 = entry.1.max(now);
        &mut entry.2
    }

    /// How many scales it keeps painters for.
    pub fn len(&self) -> usize {
        self.painters.len()
    }

    /// Whether it keeps none.
    pub fn is_empty(&self) -> bool {
        self.painters.is_empty()
    }

    /// Drops every painter (the surface closed, or its output went away).
    pub fn clear(&mut self) {
        self.painters.clear();
    }
}

/// Where text of `size` pixels goes in `area`: aligned horizontally as `align` says, centred
/// vertically.
fn align_in(area: Rectangle<i32, Physical>, size: Size<i32, Physical>, align: Align) -> Rectangle<i32, Physical> {
    let x = match align {
        Align::Start => area.loc.x,
        Align::Centre => area.loc.x + (area.size.w - size.w) / 2,
        Align::End => area.loc.x + area.size.w - size.w,
    };
    let y = area.loc.y + (area.size.h - size.h) / 2;
    Rectangle::new((x, y).into(), size)
}

/// Where the texture of a text is drawn in `area`, and its logical size. The advance box (the
/// text's own extent) is aligned in the area as text without overflow is; the texture, which also
/// holds the ink that lies outside that box, hangs off it by its origin.
fn text_box(
    area: Rectangle<i32, Physical>,
    text: &Texture,
    align: Align,
    sf: f64,
) -> (Rectangle<i32, Physical>, Size<i32, Logical>) {
    let (_, advance) = fit_up(text.advance, sf);
    let (logical, size) = fit_up(text.size, sf);
    let inside = align_in(area, advance, align);
    (Rectangle::new(inside.loc - text.origin, size), logical)
}

/// The rounded-corner clip of a primitive whose whole rectangle is `rect` (physical).
fn corner_clip(rect: Rectangle<i32, Physical>, radii: &[f32; 4], sf: f64) -> Option<CornerClip> {
    let radii = radii.map(|radius| radius * sf as f32);
    Some(CornerClip { rect, radii }).filter(CornerClip::rounds)
}

/// The physical square centred in `rect` whose side is the physical length of the rectangle's
/// shorter side, and that side in logical pixels.
///
/// `rect` is rounded at both corners, so its physical size can be a pixel less than the physical
/// length of its side (14 logical pixels at 1.25 are 18 wide from one origin and 17 from
/// another). A square of that length would then overhang the rectangle by a pixel, and an icon
/// whose clip is its own cell would be cut by it: the clip trims a whole logical pixel off the
/// icon. So the side is the longest an element can have that fits the rectangle, which is the
/// side itself except where the rounding takes a pixel.
fn square(
    origin: Point<i32, Logical>,
    rect: Rect,
    scale: Scale<f64>,
) -> (Rectangle<i32, Physical>, Size<i32, Logical>) {
    let area = physical_rect(origin, rect, scale);
    let mut side = rect.size.w.min(rect.size.h).max(1);
    let room = area.size.w.min(area.size.h);
    if physical_len(side, scale.x) > room {
        side = fit_down(room, scale.x).max(1);
    }
    let px = physical_len(side, scale.x).max(1);
    let at = (
        area.loc.x + (area.size.w - px).div_euclid(2),
        area.loc.y + (area.size.h - px).div_euclid(2),
    );
    (Rectangle::new(at.into(), (px, px).into()), (side, side).into())
}

/// A picture of `size` pixels fitted into `slot` keeping its aspect ratio, centred, with a size
/// an element can have at scale `sf` (never larger than the slot).
fn fit_picture(slot: Rectangle<i32, Physical>, size: Size<i32, Physical>, sf: f64) -> Rectangle<i32, Physical> {
    let (w, h) = (f64::from(size.w.max(1)), f64::from(size.h.max(1)));
    let fit = (f64::from(slot.size.w) / w).min(f64::from(slot.size.h) / h);
    let axis = |len: f64, limit: i32| {
        let mut logical = (len * fit / sf).round().max(1.0) as i32;
        if physical_len(logical, sf) > limit {
            logical = fit_down(limit, sf).max(1);
        }
        physical_len(logical, sf)
    };
    let fitted = Size::from((axis(w, slot.size.w), axis(h, slot.size.h)));
    Rectangle::new(
        (
            slot.loc.x + (slot.size.w - fitted.w) / 2,
            slot.loc.y + (slot.size.h - fitted.h) / 2,
        )
            .into(),
        fitted,
    )
}

/// The physical length of `logical` pixels at scale `sf` for an element on a whole pixel.
fn physical_len(logical: i32, sf: f64) -> i32 {
    (f64::from(logical) * sf).round() as i32
}

/// The largest logical length whose physical length at `sf` is at most `px` (0 if none).
fn fit_down(px: i32, sf: f64) -> i32 {
    let mut logical = (f64::from(px) / sf).floor().max(0.0) as i32;
    while logical > 0 && physical_len(logical, sf) > px {
        logical -= 1;
    }
    while physical_len(logical + 1, sf) <= px {
        logical += 1;
    }
    logical
}

/// The smallest logical length whose physical length at `sf` is at least `px`.
fn fit_up_len(px: i32, sf: f64) -> i32 {
    let mut logical = (f64::from(px) / sf).ceil().max(0.0) as i32;
    while logical > 0 && physical_len(logical - 1, sf) >= px {
        logical -= 1;
    }
    while physical_len(logical, sf) < px {
        logical += 1;
    }
    logical
}

/// The smallest size an element can have at `sf` that holds `size` pixels: the logical size and
/// its physical size.
fn fit_up(size: Size<i32, Physical>, sf: f64) -> (Size<i32, Logical>, Size<i32, Physical>) {
    let logical = Size::from((fit_up_len(size.w, sf), fit_up_len(size.h, sf)));
    (
        logical,
        Size::from((physical_len(logical.w, sf), physical_len(logical.h, sf))),
    )
}

/// The logical size nearest to `size` pixels at `sf` (for a size [`fit_picture`] made).
fn logical_for(size: Size<i32, Physical>, sf: f64) -> Size<i32, Logical> {
    Size::from((fit_up_len(size.w, sf), fit_up_len(size.h, sf)))
}

/// `image` in the top-left corner of a transparent image of `size` pixels.
fn pad(image: &Image, size: Size<i32, Physical>) -> Image {
    let (w, h) = (
        size.w.max(image.width as i32) as u32,
        size.h.max(image.height as i32) as u32,
    );
    if (w, h) == (image.width, image.height) {
        return image.clone();
    }
    let mut padded = Image::new(w, h);
    let row = image.width as usize * 4;
    for y in 0..image.height {
        let from = image.offset(0, y);
        let to = padded.offset(0, y);
        padded.pixels[to..to + row].copy_from_slice(&image.pixels[from..from + row]);
    }
    padded
}

/// `image` centred on a transparent square of its longer side. An icon is drawn in a square
/// slot, so one that is not square (a wide or tall PNG, a window's own buffer, the raster
/// thread's downscale of either) would be stretched to fill it: this keeps its proportions and
/// all of it.
fn squared(image: &Image) -> Image {
    if image.width == image.height {
        return image.clone();
    }
    let side = image.width.max(image.height);
    let (dx, dy) = ((side - image.width) / 2, (side - image.height) / 2);
    let mut square = Image::new(side, side);
    let row = image.width as usize * 4;
    for y in 0..image.height {
        let from = image.offset(0, y);
        let to = square.offset(dx, y + dy);
        square.pixels[to..to + row].copy_from_slice(&image.pixels[from..from + row]);
    }
    square
}

/// Where a texture element goes: its top-left corner (whole physical pixels), the part of
/// the texture it shows (texture pixels) and its logical size.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    location: Point<i32, Physical>,
    src: Rectangle<f64, Logical>,
    size: Size<i32, Logical>,
}

impl Placement {
    fn memory_element(
        &self,
        renderer: &mut VulkanRenderer,
        buffer: &MemoryRenderBuffer,
        alpha: Option<f32>,
    ) -> Result<MemoryRenderBufferRenderElement<VulkanRenderer>, crate::render::VulkanError> {
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            self.location.to_f64(),
            buffer,
            alpha,
            Some(self.src),
            Some(self.size),
            Kind::Unspecified,
        )
    }
}

/// A texture of `texture` pixels drawn over `dest` (physical, whole pixels, the physical size
/// of `logical` at `sf`), cut to `clip`. `None` when nothing of it is visible.
fn place(
    dest: Rectangle<i32, Physical>,
    logical: Size<i32, Logical>,
    texture: Size<i32, Physical>,
    clip: Option<Rectangle<i32, Physical>>,
    sf: f64,
) -> Option<Placement> {
    let full = Rectangle::from_size((f64::from(texture.w), f64::from(texture.h)).into());
    place_src(dest, logical, full, clip, sf)
}

/// [`place`] for a texture of which only `src` (texture pixels) is drawn over `dest`.
fn place_src(
    dest: Rectangle<i32, Physical>,
    logical: Size<i32, Logical>,
    src: Rectangle<f64, Logical>,
    clip: Option<Rectangle<i32, Physical>>,
    sf: f64,
) -> Option<Placement> {
    let Some(clip) = clip else {
        return Some(Placement {
            location: dest.loc,
            src,
            size: logical,
        });
    };
    let clip_end = (clip.loc.x + clip.size.w, clip.loc.y + clip.size.h);
    let (x, w, lw) = crop_axis(dest.loc.x, dest.size.w, logical.w, clip.loc.x, clip_end.0, sf)?;
    let (y, h, lh) = crop_axis(dest.loc.y, dest.size.h, logical.h, clip.loc.y, clip_end.1, sf)?;
    // Texture pixels per physical pixel of the destination.
    let ratio = (
        src.size.w / f64::from(dest.size.w.max(1)),
        src.size.h / f64::from(dest.size.h.max(1)),
    );
    Some(Placement {
        location: (x, y).into(),
        src: Rectangle::new(
            (
                src.loc.x + f64::from(x - dest.loc.x) * ratio.0,
                src.loc.y + f64::from(y - dest.loc.y) * ratio.1,
            )
                .into(),
            (f64::from(w) * ratio.0, f64::from(h) * ratio.1).into(),
        ),
        size: (lw, lh).into(),
    })
}

/// One axis of [`place`]: the part of `[start, start + len)` inside `[clip_start, clip_end)`
/// as (start, length, logical length). A cut span is trimmed to the longest length an element
/// can have, on the side the clip cuts (the start when it cuts both), so it never reaches past
/// the clip.
fn crop_axis(start: i32, len: i32, logical: i32, clip_start: i32, clip_end: i32, sf: f64) -> Option<(i32, i32, i32)> {
    let (lo, hi) = (start.max(clip_start), (start + len).min(clip_end));
    if hi <= lo {
        return None;
    }
    if lo == start && hi == start + len {
        return Some((start, len, logical));
    }
    let logical = fit_down(hi - lo, sf);
    if logical == 0 {
        return None;
    }
    let span = physical_len(logical, sf);
    let at = if lo > start && hi == start + len { hi - span } else { lo };
    Some((at, span, logical))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The geometry smithay gives an element at `location` with logical `size` at `sf`.
    fn geometry(p: &Placement, sf: f64) -> Rectangle<i32, Physical> {
        let location = p.location.to_f64();
        let far = (p.size.to_f64().to_physical(Scale::from(sf)).to_point() + location).to_i32_round();
        Rectangle::from_extremities(location.to_i32_round(), far)
    }

    #[test]
    fn lengths_elements_can_have() {
        // At 1.5 a logical length gives 1.5 px each: 100 px is not possible, 99 and 101 are.
        assert_eq!(physical_len(66, 1.5), 99);
        assert_eq!(physical_len(67, 1.5), 101);
        assert_eq!(fit_down(100, 1.5), 66);
        assert_eq!(fit_up_len(100, 1.5), 67);
        assert_eq!(fit_down(101, 1.5), 67);
        assert_eq!(fit_up_len(101, 1.5), 67);
        // At 2 only even lengths.
        assert_eq!((fit_down(101, 2.0), fit_up_len(101, 2.0)), (50, 51));
        assert_eq!((fit_down(1, 2.0), fit_up_len(1, 2.0)), (0, 1));
        assert_eq!(
            fit_up(Size::from((101, 20)), 2.0),
            (Size::from((51, 10)), Size::from((102, 20)))
        );
        // At 1 everything, and at 1.25 the rounding of both ways agrees.
        for px in 0..300 {
            assert_eq!(fit_down(px, 1.0), px);
            assert_eq!(fit_up_len(px, 1.0), px);
            for sf in [1.25, 1.5, 1.75, 2.0, 3.0] {
                let down = fit_down(px, sf);
                let up = fit_up_len(px, sf);
                assert!(
                    physical_len(down, sf) <= px && physical_len(down + 1, sf) > px,
                    "{px} at {sf}"
                );
                assert!(physical_len(up, sf) >= px, "{px} at {sf}");
                assert!(up == 0 || physical_len(up - 1, sf) < px, "{px} at {sf}");
            }
        }
    }

    #[test]
    fn an_uncropped_texture_is_drawn_whole_and_one_to_one() {
        for sf in [1.0, 1.25, 1.5, 2.0] {
            let (logical, size) = fit_up(Size::from((101, 17)), sf);
            let dest = Rectangle::new((40, 30).into(), size);
            let p = place(dest, logical, size, None, sf).unwrap();
            assert_eq!(
                p.src,
                Rectangle::from_size((f64::from(size.w), f64::from(size.h)).into())
            );
            assert_eq!(geometry(&p, sf), dest, "at {sf} the element covers exactly the texture");
        }
        // A viewport that contains it changes nothing either.
        let dest = prect(40, 30, 99, 18);
        let clipped = place(dest, (66, 12).into(), (99, 18).into(), Some(prect(0, 0, 500, 500)), 1.5);
        assert_eq!(clipped, place(dest, (66, 12).into(), (99, 18).into(), None, 1.5));
    }

    #[test]
    fn a_texture_cut_by_the_viewport_shows_the_matching_part() {
        // At scale 1, 100x40 at (10,90) under a viewport ending at y 110: the top 20 rows.
        let p = place(
            prect(10, 90, 100, 40),
            (100, 40).into(),
            (100, 40).into(),
            Some(prect(0, 50, 300, 60)),
            1.0,
        )
        .unwrap();
        assert_eq!(p.location, (10, 90).into());
        assert_eq!(p.src, Rectangle::new((0.0, 0.0).into(), (100.0, 20.0).into()));
        assert_eq!(p.size, Size::from((100, 20)));
        // Cut at the top instead: the bottom rows, from row 10 of the texture.
        let p = place(
            prect(10, 40, 100, 40),
            (100, 40).into(),
            (100, 40).into(),
            Some(prect(0, 50, 300, 60)),
            1.0,
        )
        .unwrap();
        assert_eq!(p.location, (10, 50).into());
        assert_eq!(p.src, Rectangle::new((0.0, 10.0).into(), (100.0, 30.0).into()));
        // Entirely outside, or less than a logical pixel inside: nothing.
        assert!(place(
            prect(10, 200, 100, 40),
            (100, 40).into(),
            (100, 40).into(),
            Some(prect(0, 50, 300, 60)),
            1.0
        )
        .is_none());
        assert!(place(
            prect(10, 109, 100, 40),
            (50, 20).into(),
            (100, 40).into(),
            Some(prect(0, 50, 300, 60)),
            2.0
        )
        .is_none());

        // A texture of another resolution (an icon decoded at 64 px into a 32 px slot): the
        // source rectangle scales with it.
        let p = place(
            prect(0, 0, 32, 32),
            (32, 32).into(),
            (64, 64).into(),
            Some(prect(0, 8, 32, 100)),
            1.0,
        )
        .unwrap();
        assert_eq!(p.src, Rectangle::new((0.0, 16.0).into(), (64.0, 48.0).into()));
        assert_eq!(p.size, Size::from((32, 24)));
    }

    #[test]
    fn cut_textures_never_reach_past_the_viewport() {
        // Every placement of a 60 x 45 px texture sliding through a viewport, at every scale:
        // the element stays inside the viewport and inside its destination, loses less than
        // 1.5 px to trimming on the cut side, and shows the part of the texture it covers.
        for sf in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let (logical, size) = fit_up(Size::from((60, 45)), sf);
            let viewport = prect(0, 100, 400, 151);
            for y in 40..260 {
                let dest = Rectangle::new((20, y).into(), size);
                let Some(p) = place(dest, logical, size, Some(viewport), sf) else {
                    let visible = dest.intersection(viewport).map_or(0, |v| v.size.h);
                    assert!(
                        f64::from(visible) < sf + 0.5,
                        "{visible} px visible, nothing drawn at {sf}"
                    );
                    continue;
                };
                let g = geometry(&p, sf);
                assert!(viewport.contains_rect(g), "{g:?} leaves the viewport at {sf} (y {y})");
                assert!(dest.contains_rect(g), "{g:?} leaves {dest:?} at {sf}");
                let visible = dest.intersection(viewport).unwrap();
                assert!(
                    f64::from(visible.size.h - g.size.h) < sf,
                    "{visible:?} vs {g:?} at {sf}"
                );
                // 1:1: texture rows = element rows, starting at the element's row in the dest.
                assert_eq!(p.src.size.h, f64::from(g.size.h));
                assert_eq!(p.src.loc.y, f64::from(g.loc.y - dest.loc.y));
                assert_eq!(g.size.w, size.w, "not cut sideways");
            }
        }
    }

    #[test]
    fn pictures_fit_their_slot() {
        // A 16:9 picture in a 220x124 slot at scale 1: full width, centred vertically.
        let slot = prect(100, 50, 220, 124);
        let fitted = fit_picture(slot, (1920, 1080).into(), 1.0);
        assert_eq!(fitted.size.w, 220);
        assert_eq!(fitted.size.h, 124);
        let fitted = fit_picture(slot, (400, 800).into(), 1.0);
        assert_eq!(fitted, prect(100 + (220 - 62) / 2, 50, 62, 124));
        // At 1.5 the fitted size is one an element can have, and inside the slot.
        for (w, h) in [(1920, 1080), (1000, 1000), (300, 900), (5000, 200)] {
            for sf in [1.25, 1.5, 2.0] {
                let slot = prect(33, 71, 331, 187);
                let fitted = fit_picture(slot, (w, h).into(), sf);
                assert!(slot.contains_rect(fitted), "{fitted:?} at {sf}");
                let logical = logical_for(fitted.size, sf);
                assert_eq!(physical_len(logical.w, sf), fitted.size.w);
                assert_eq!(physical_len(logical.h, sf), fitted.size.h);
            }
        }
    }

    #[test]
    fn text_is_aligned_and_centred_vertically() {
        let area = prect(100, 50, 200, 30);
        let size = Size::from((81, 20));
        assert_eq!(align_in(area, size, Align::Start), prect(100, 55, 81, 20));
        assert_eq!(align_in(area, size, Align::Centre), prect(159, 55, 81, 20));
        assert_eq!(align_in(area, size, Align::End), prect(219, 55, 81, 20));
        // Padded a pixel taller than the line: still centred, overlapping by at most a pixel.
        assert_eq!(align_in(prect(0, 0, 50, 17), (40, 18).into(), Align::Start).loc.y, 0);
        // Without pictures every slot shows its placeholder.
        assert!(NoThumbnails.thumbnail(ThumbKey(1)).is_none());
    }

    #[test]
    fn a_glyph_wider_than_its_advance_hangs_evenly_off_its_box() {
        // A 24 px glyph whose advance box is 14 x 30 and whose ink reaches 5 px past the box on
        // each side and 2 above it: centred in a 20 x 30 label, the box (not the texture) is
        // centred, so the ink stays where the font put it and nothing is cut by the label.
        let image = Image::new(24, 32);
        let mut text = Texture::new(&image);
        text.origin = (5, 2).into();
        text.advance = (14, 30).into();
        for sf in [1.0, 1.25, 1.5, 2.0] {
            let area = prect(100, 40, 20, 30);
            let (dest, logical) = text_box(area, &text, Align::Centre, sf);
            let plain = align_in(area, fit_up(text.advance, sf).1, Align::Centre);
            assert_eq!(dest.loc, plain.loc - Point::from((5, 2)), "at {sf}");
            let whole = fit_up(Size::from((24, 32)), sf);
            assert_eq!(dest.size, whole.1, "the whole texture at {sf}");
            assert_eq!(logical, whole.0);
        }
        // Without overflow the box is the texture and nothing moves.
        let flat = Texture::new(&Image::new(14, 30));
        assert_eq!(
            text_box(prect(0, 0, 20, 30), &flat, Align::Start, 1.0).0,
            align_in(prect(0, 0, 20, 30), (14, 30).into(), Align::Start)
        );
    }

    /// A buffer's id is what the damage tracker follows an element by (the buffer's `Debug` shows
    /// it): primitives that draw the same texture must not share one, or a label that changes
    /// leaves its old picture behind while another label still reads the same.
    #[test]
    fn primitives_of_one_texture_draw_from_buffers_of_their_own() {
        let mut painter = Painter::new();
        let mut used = Used::default();
        let hundred = Texture::new(&Image::new(28, 16));
        let ninety = Texture::new(&Image::new(21, 16));
        let (first, second) = ((7, 0), (8, 0));
        let a = format!("{:?}", painter.buffer(first, &hundred, &mut used));
        let b = format!("{:?}", painter.buffer(second, &hundred, &mut used));
        assert_ne!(a, b, "two labels reading the same text");

        // The next paint: each keeps its own buffer, so neither is damaged for nothing.
        painter.sweep(&used);
        let mut used = Used::default();
        assert_eq!(format!("{:?}", painter.buffer(first, &hundred, &mut used)), a);
        assert_eq!(format!("{:?}", painter.buffer(second, &hundred, &mut used)), b);

        // The first label changes to a text of its own: a new buffer, the second's is kept.
        painter.sweep(&used);
        let mut used = Used::default();
        let now = format!("{:?}", painter.buffer(first, &ninety, &mut used));
        assert!(now != a && now != b);
        assert_eq!(format!("{:?}", painter.buffer(second, &hundred, &mut used)), b);

        // A label no longer drawn gives its buffer up.
        painter.sweep(&used);
        let mut used = Used::default();
        painter.buffer(second, &hundred, &mut used);
        painter.sweep(&used);
        assert_eq!(painter.buffers.len(), 1);
    }

    #[test]
    fn a_wide_or_tall_icon_is_centred_in_a_square_not_stretched() {
        let mut wide = Image::new(6, 2);
        wide.pixels.fill(9);
        let square = squared(&wide);
        assert_eq!((square.width, square.height), (6, 6));
        let row = |y: u32| &square.pixels[square.offset(0, y)..square.offset(6, y)];
        let opaque = |y: u32| row(y).iter().all(|&b| b == 9);
        assert!(!opaque(0) && !opaque(1) && opaque(2) && opaque(3) && !opaque(4) && !opaque(5));
        let mut tall = Image::new(2, 5);
        tall.pixels.fill(9);
        let square = squared(&tall);
        assert_eq!((square.width, square.height), (5, 5));
        // Three columns over two: the extra one goes to the far side.
        assert_eq!(square.pixels[square.offset(0, 0)..square.offset(1, 0)], [0; 4]);
        assert_eq!(square.pixels[square.offset(1, 0)..square.offset(3, 0)], [9; 8]);
        assert_eq!(square.pixels[square.offset(3, 0)..square.offset(5, 0)], [0; 8]);
        let round = Image::new(3, 3);
        assert_eq!(squared(&round), round);
    }

    #[test]
    fn padding_keeps_the_pixels_in_the_top_left_corner() {
        let mut image = Image::new(3, 2);
        image.pixels.fill(7);
        let padded = pad(&image, (5, 3).into());
        assert_eq!((padded.width, padded.height), (5, 3));
        assert_eq!(&padded.pixels[padded.offset(0, 1)..padded.offset(3, 1)], &[7; 12]);
        assert_eq!(&padded.pixels[padded.offset(3, 0)..padded.offset(5, 0)], &[0; 8]);
        assert_eq!(&padded.pixels[padded.offset(0, 2)..], &[0; 20]);
        assert_eq!(pad(&image, (3, 2).into()), image);
    }

    /// What an icon primitive of `rect` shows at `scale` when its clip is `clip` (logical):
    /// the placement of a texture of `texture` pixels, and the square it was meant to fill.
    fn icon_shown(
        origin: (i32, i32),
        rect: Rect,
        clip: Rect,
        scale: f64,
        texture: i32,
    ) -> (Option<Placement>, Rectangle<i32, Physical>) {
        let scale = Scale::from(scale);
        let (area, logical) = square(origin.into(), rect, scale);
        let clip = physical_rect(origin.into(), clip, scale);
        (
            place(area, logical, (texture, texture).into(), Some(clip), scale.x),
            area,
        )
    }

    #[test]
    fn an_icon_is_drawn_whole_wherever_its_cell_falls_on_the_pixel_grid() {
        // A cell clipped to its own rectangle (the tile of a scrolled list, a bar cell) at every
        // scale the panel meets: the icon is the physical square of its side, inside the cell, and
        // shows the whole of its texture, whatever the rounding of the cell's two corners does.
        let mut cut = Vec::new();
        for sf in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5] {
            for origin in [(0, 0), (3, 1), (7, 5)] {
                for side in [8, 12, 14, 16, 18, 20, 22, 24, 28, 32, 40, 42] {
                    for x in 0..24 {
                        for y in 0..6 {
                            let cell = super::super::rect(x, y, side, side);
                            let (placed, area) = icon_shown(origin, cell, cell, sf, 64);
                            let cell_px = physical_rect(origin.into(), cell, Scale::from(sf));
                            // A pixel of rounding may cost a logical pixel of the side, no more.
                            let whole = placed.is_some_and(|p| {
                                (p.src.size.w - 64.0).abs() < 1e-6
                                    && (p.src.size.h - 64.0).abs() < 1e-6
                                    && (side - 1..=side).contains(&p.size.w)
                                    && physical_len(p.size.w, sf) == area.size.w
                                    && p.location == area.loc
                            });
                            if !whole || !cell_px.contains_rect(area) {
                                cut.push((sf, origin, side, x, y));
                            }
                        }
                    }
                }
            }
        }
        let shown = &cut[..cut.len().min(8)];
        assert!(cut.is_empty(), "{} icons cut, e.g. {shown:?}", cut.len());
    }

    #[test]
    fn squares_are_centred_and_icon_sources_hash_by_identity() {
        let (area, logical) = square((0, 0).into(), super::super::rect(10, 10, 40, 20), Scale::from(1.5));
        assert_eq!(logical, Size::from((20, 20)));
        assert_eq!(area.size, Size::from((30, 30)));
        assert_eq!(area.loc, (15 + (60 - 30) / 2, 15).into());

        let image = Arc::new(Image::new(1, 1));
        let a = IconSource {
            name: None,
            buffers: vec![(1, image.clone())],
            app_id: "foot".into(),
            ..IconSource::default()
        };
        let same = a.clone();
        let other = IconSource {
            buffers: vec![(1, Arc::new(Image::new(1, 1)))],
            ..a.clone()
        };
        assert_eq!(icon_hash(&a), icon_hash(&same));
        assert_ne!(icon_hash(&a), icon_hash(&other));
        assert_ne!(icon_hash(&a), icon_hash(&IconSource::default()));
        // What stands in for a missing icon is part of what is drawn.
        let marked = IconSource {
            fallback: Some(crate::decor::icons::ProtocolIcon::X11),
            ..a.clone()
        };
        assert_ne!(icon_hash(&a), icon_hash(&marked));
    }

    #[test]
    fn a_pending_icon_is_retried_and_only_a_real_miss_is_cached() {
        use std::sync::mpsc;

        use crate::decor::DecorationsConfig;

        let mut deco = Decorations::new(&DecorationsConfig {
            icon_theme: "hicolor".into(),
            ..DecorationsConfig::default()
        });
        let (sender, answers) = mpsc::channel();
        deco.enable_raster(Box::new(move |done| {
            let _ = sender.send(done);
        }));
        let source = IconSource {
            name: Some("skarn-kit-no-such-icon".into()),
            ..IconSource::default()
        };
        let mut painter = Painter::new();
        let mut used = Used::default();
        assert!(painter.icon(&mut deco, &source, 32, &mut used).is_none());
        assert!(painter.pending, "on its way: paint again");
        assert!(
            painter.icons.is_empty() && used.icons.is_empty(),
            "a pending lookup is not a miss"
        );

        let done = answers
            .recv_timeout(Duration::from_secs(20))
            .expect("the raster thread answers");
        assert!(deco.on_raster_done(done));
        painter.pending = false;
        assert!(
            painter.icon(&mut deco, &source, 32, &mut used).is_none(),
            "there is no such icon"
        );
        assert!(!painter.pending);
        assert_eq!(painter.icons.len(), 1, "a real miss is cached");
    }

    #[test]
    fn pictures_fill_their_slot_as_their_fit_says() {
        let slot = prect(10, 20, 200, 100);
        let logical = Size::from((200, 100));
        // A square picture of 400 px.
        let square = Size::from((400, 400));
        let (dest, size, src) = fit_image(slot, logical, square, Fit::Stretch, 1.0);
        assert_eq!((dest, size), (slot, logical));
        assert_eq!(src, Rectangle::from_size((400.0, 400.0).into()));
        // Cover: the middle band of the picture, the slot's shape, fills the slot.
        let (dest, _, src) = fit_image(slot, logical, square, Fit::Cover, 1.0);
        assert_eq!(dest, slot);
        assert_eq!(src, Rectangle::new((0.0, 100.0).into(), (400.0, 200.0).into()));
        // Contain: all of it, as tall as the slot, centred.
        let (dest, size, src) = fit_image(slot, logical, square, Fit::Contain, 1.0);
        assert_eq!(dest, prect(60, 20, 100, 100));
        assert_eq!(size, Size::from((100, 100)));
        assert_eq!(src, Rectangle::from_size((400.0, 400.0).into()));

        // A cut through a cropped picture shows the matching part of the crop.
        let src = Rectangle::new((0.0, 100.0).into(), (400.0, 200.0).into());
        let p = place_src(slot, logical, src, Some(prect(0, 70, 300, 100)), 1.0).unwrap();
        assert_eq!(p.location, (10, 70).into());
        assert_eq!(p.src, Rectangle::new((0.0, 200.0).into(), (400.0, 100.0).into()));
        assert_eq!(p.size, Size::from((200, 50)));
    }

    /// 02 §17.1's secret row: a secret typed into a field is drawn as dots, and neither the frame
    /// nor the painter's caches ever hold it.
    #[test]
    fn a_secret_never_reaches_the_frame_or_the_caches() {
        use crate::decor::DecorationsConfig;

        const SENTINEL: &str = "hunter2-SENTINEL-åäö";
        let font = Font {
            size: 13.0,
            bold: false,
            family: FontFamily::Panel,
        };
        let white = Rgba::rgb(255, 255, 255);
        let id = super::super::widget_id("secret");
        let mut frame = Frame::new((300, 40).into());
        let field = super::super::rect(10, 5, 280, 30);
        frame.dots((id, 0), field, SENTINEL.chars().count(), font, white, Align::Start);
        let Prim::Dots { len, .. } = frame.prims[0].clone() else {
            panic!("dots: {:?}", frame.prims);
        };
        assert_eq!(usize::from(len), SENTINEL.chars().count());
        assert!(!format!("{frame:?}").contains("hunter2"), "{frame:?}");
        // A longer secret shows the most dots there are; none, nothing.
        frame.dots((id, 1), field, 1000, font, white, Align::Start);
        assert!(matches!(frame.prims[1], Prim::Dots { len: text::MAX_DOTS, .. }));
        frame.dots((id, 2), field, 0, font, white, Align::Start);
        assert_eq!(frame.prims.len(), 2);

        // The painter's dots: a row made from the count, keyed by the font, the colour and the
        // count only.
        // A theme is named, so nothing asks gsettings for one.
        let mut deco = Decorations::new(&DecorationsConfig {
            icon_theme: "hicolor".into(),
            ..DecorationsConfig::default()
        });
        deco.text_renderer();
        let mut painter = Painter::new();
        let mut used = Used::default();
        let Some(row) = painter.dots(&mut deco, font, white, len, 1000, 1.5, &mut used) else {
            return; // No fonts on this machine.
        };
        assert_eq!(painter.dots.len(), 1);
        assert!(painter.texts.is_empty() && painter.paragraphs.is_empty());
        let debug = format!("{painter:?} {:?}", painter.dots.keys().collect::<Vec<_>>());
        assert!(!debug.contains("hunter2"), "{debug}");
        // A field too narrow for all of them shows as many as fit.
        let narrow = painter.dots(&mut deco, font, white, len, row.size.w / 2, 1.5, &mut used).unwrap();
        let half = row.size.w / 2;
        assert!(narrow.size.w <= half + 2 && narrow.size.w > half / 2, "{} of {}", narrow.size.w, row.size.w);
        // Swept like everything else once a paint stops drawing them.
        painter.sweep(&used);
        assert!(!painter.dots.is_empty());
        painter.sweep(&Used::default());
        assert!(painter.dots.is_empty());
    }

    #[test]
    fn paragraphs_are_shared_and_blank_ones_add_nothing() {
        let font = Font {
            size: 13.0,
            bold: false,
            family: FontFamily::Panel,
        };
        let (white, blue) = (Rgba::rgb(255, 255, 255), Rgba::rgb(0x3d, 0xae, 0xe9));
        let id = super::super::widget_id("body");
        let text = Arc::new(RichText::plain("Hello there"));
        let mut frame = Frame::new((300, 100).into());
        let r = super::super::rect(10, 10, 200, 60);
        frame.paragraph((id, 0), r, &text, font, white, blue, 3, Align::Start);
        frame.paragraph((id, 1), r, &Arc::new(RichText::plain("  ")), font, white, blue, 3, Align::Start);
        frame.paragraph((id, 2), r, &text, font, white, blue, 0, Align::Start);
        frame.paragraph((id, 3), super::super::rect(0, 0, 0, 10), &text, font, white, blue, 3, Align::Start);
        assert_eq!(frame.prims.len(), 1);
        let prim = &frame.prims[0];
        assert_eq!((prim.key(), prim.rect(), prim.clip()), ((id, 0), r, None));
        let Prim::Paragraph { text: shared, .. } = prim else {
            panic!("a paragraph: {prim:?}");
        };
        assert!(Arc::ptr_eq(shared, &text), "not copied");
    }

    #[test]
    fn opacity_multiplies_fills_without_new_commits_when_unchanged() {
        let mut painter = Painter::new();
        let (key, size, colour) = ((1, 0), Size::from((40, 20)), Rgba::rgba(0x20, 0x40, 0x80, 0xf0));
        let commit = |painter: &mut Painter, opacity: f32| painter.solid(key, size, colour, opacity).commit();

        let opaque = commit(&mut painter, 1.0);
        assert_eq!(commit(&mut painter, 1.0), opaque, "an idle repaint commits nothing");
        let half = commit(&mut painter, 0.5);
        assert_ne!(half, opaque, "a fade step is a new commit");
        assert_eq!(commit(&mut painter, 0.5), half, "the same step again is not");
        assert_eq!(commit(&mut painter, 1.0), commit(&mut painter, 1.0));

        // The colour is premultiplied, so every channel follows the opacity.
        let full = colour.to_color32f();
        let faded = faded_premultiplied(colour, 0.5);
        for (a, b) in [
            (full.r(), faded.r()),
            (full.g(), faded.g()),
            (full.b(), faded.b()),
            (full.a(), faded.a()),
        ] {
            assert!((a * 0.5 - b).abs() < 1e-6, "{a} {b}");
        }
        assert_eq!(faded_premultiplied(colour, 1.0), full);
        assert_eq!(faded_premultiplied(colour, -1.0).a(), 0.0);
    }

    #[test]
    fn shapes_are_cached_by_their_quantised_key_and_swept() {
        use super::super::{shape::Paint, Caps, Shape};

        let dial = |sweep: f32| Shape::Arc {
            start: 240.0,
            sweep,
            width: 8.0,
            caps: Caps::Round,
            paint: Paint::Solid(Rgba::rgb(0x3d, 0xae, 0xe9)),
        };
        let key = |sweep: f32| ShapeKey::new(&dial(sweep), (68, 68).into(), (102, 102).into());
        let mut painter = Painter::new();
        let mut used = Used::default();
        let first = painter.shape(key(120.0), &mut used).expect("drawn");
        assert_eq!(first.size, Size::from((102, 102)));
        // An easing step too small to see is the same texture; a visible one is another.
        painter.shape(key(120.004), &mut used);
        assert_eq!(painter.shapes.len(), 1);
        painter.shape(key(121.0), &mut used);
        assert_eq!(painter.shapes.len(), 2);
        // The paint that drew only the new value keeps only it.
        let mut next = Used::default();
        painter.shape(key(121.0), &mut next);
        painter.sweep(&next);
        assert_eq!(painter.shapes.keys().collect::<Vec<_>>(), vec![&key(121.0)]);
        // Too large: nothing, and remembered as nothing.
        let huge = ShapeKey::new(&dial(90.0), (5000, 5000).into(), (10_000, 10_000).into());
        assert!(painter.shape(huge, &mut next).is_none());
        assert!(painter.shapes.contains_key(&huge));
        // A frame keeps a shape that draws nothing, so its element stays in the list.
        let mut frame = Frame::new((100, 100).into());
        frame.shape((1, 0), super::super::rect(10, 10, 68, 68), dial(0.0));
        frame.shape((1, 1), super::super::rect(10, 10, 0, 68), dial(90.0));
        assert_eq!(frame.prims.len(), 1);
        assert_eq!(frame.prims[0].rect(), super::super::rect(10, 10, 68, 68));
    }

    #[test]
    fn offsets_move_by_whole_physical_pixels() {
        assert_eq!(physical_shift((0.0, 0.0).into(), 1.5), Point::from((0, 0)));
        assert_eq!(physical_shift((10.0, -4.4).into(), 1.5), Point::from((15, -7)));
        assert_eq!(physical_shift((0.3, f64::NAN).into(), 2.0), Point::from((1, 0)));
        let r = moved(prect(10, 20, 30, 40), (5, -5).into());
        assert_eq!(r, prect(15, 15, 30, 40), "the size never changes");
    }

    #[test]
    fn a_shadow_reaches_three_sigma_past_its_grown_and_moved_box() {
        // A card at (30, 60) 150 x 90 physical (100 x 60 at 1.5), σ 12, spread 2, 4 down.
        let card = prect(30, 60, 150, 90);
        let (geometry, shadow) = shadow_geometry(card, [8.0, 8.0, 0.0, 8.0], 12.0, 2, (0, 4), 1.5, None, None).unwrap();
        // The box: grown by 3 px and moved by 6 px, all physical; σ 18 reaches 54 px.
        let boxed = prect(27, 63, 156, 96);
        assert_eq!(shadow.sigma, 18.0);
        assert_eq!(geometry, prect(27 - 54, 63 - 54, 156 + 108, 96 + 108));
        // The box is kept relative to the element, and its round corners grow with it.
        assert_eq!(shadow.rect, Rectangle::new(boxed.loc - geometry.loc, boxed.size));
        assert_eq!(shadow.radii, [15.0, 15.0, 0.0, 15.0]);
        assert_eq!(shadow.color, Color32F::TRANSPARENT);
        // A clip cuts the element but not the box: the part that shows is the same shadow.
        let clip = prect(0, 0, 100, 100);
        let (cut, cut_shadow) = shadow_geometry(card, [8.0; 4], 12.0, 2, (0, 4), 1.5, Some(clip), None).unwrap();
        assert_eq!(cut, prect(0, 9, 100, 91));
        assert_eq!(cut_shadow.rect.loc + cut.loc, boxed.loc);
        // Nothing to cast, or nothing of it showing: no element.
        assert!(shadow_geometry(card, [0.0; 4], 12.0, -80, (0, 0), 1.0, None, None).is_none());
        assert!(shadow_geometry(card, [0.0; 4], 12.0, 0, (0, 0), 1.0, Some(prect(0, 0, 5, 5)), None).is_none());
        // No blur, or a nonsense one, still reaches the half-pixel floor's 2 px.
        let (sharp, _) = shadow_geometry(card, [0.0; 4], f32::NAN, 0, (0, 0), 1.0, None, None).unwrap();
        assert_eq!(sharp, prect(28, 58, 154, 94));
    }

    #[test]
    fn a_shadow_keeps_its_element_until_it_changes_and_moves_without_a_new_commit() {
        use smithay::backend::renderer::element::Element;

        let mut part = ShadowPart::new();
        let (geometry, shadow) = shadow_geometry(prect(0, 0, 100, 60), [8.0; 4], 12.0, 0, (0, 4), 1.0, None, None).unwrap();
        let shadow = ShadowParams {
            color: faded_premultiplied(Rgba::rgba(0, 0, 0, 102), 1.0),
            ..shadow
        };
        let first = part.element(geometry, shadow);
        let again = part.element(geometry, shadow);
        assert_eq!(first.current_commit(), again.current_commit());
        // Moved (a slide): same commit, new place.
        let moved = part.element(Rectangle::new((5, 7).into(), geometry.size), shadow);
        assert_eq!(moved.current_commit(), first.current_commit());
        assert_eq!(moved.shadow().rect.loc, shadow.rect.loc + Point::from((5, 7)));
        // Faded: a new commit, the same id.
        let faded = ShadowParams {
            color: faded_premultiplied(Rgba::rgba(0, 0, 0, 102), 0.5),
            ..shadow
        };
        let fading = part.element(geometry, faded);
        assert_ne!(fading.current_commit(), first.current_commit());
        assert_eq!(fading.id(), first.id());
    }

    #[test]
    fn frames_keep_shadows_behind_their_cards_and_transparent_ones_in_place() {
        let mut frame = Frame::new((100, 60).into());
        let clear = Rgba::rgba(0, 0, 0, 0);
        frame.shadow((1, 0), frame.bounds(), [8.0; 4], 12.0, 0, (0, 4), clear);
        frame.fill((1, 1), frame.bounds(), Rgba::rgb(1, 2, 3), [8.0; 4]);
        let black = Rgba::rgb(0, 0, 0);
        frame.shadow((2, 0), Rectangle::default(), [0.0; 4], 12.0, 0, (0, 0), black);
        // An empty box adds nothing, a transparent one stays.
        assert_eq!(frame.prims.len(), 2);
        assert!(matches!(frame.prims[0], Prim::Shadow { key: (1, 0), .. }));
        assert_eq!(frame.prims[0].rect(), frame.bounds());
    }

    #[test]
    fn painter_sets_keep_display_and_capture_scales_apart() {
        let s = Duration::from_secs;
        let mut set = PainterSet::new();
        // The display paints at 1.5; a capture of the output at 1.
        let grey = Rgba::rgb(1, 2, 3);
        set.painter(1.5, s(0)).solid((1, 0), (10, 10).into(), grey, 1.0);
        set.painter(1.0, s(0)).solid((2, 0), (10, 10).into(), grey, 1.0);
        assert_eq!(set.len(), 2);
        let display = set.painter(1.5, s(1));
        assert!(display.solids.contains_key(&(1, 0)) && !display.solids.contains_key(&(2, 0)));
        // A paint by one sweeps only its own caches.
        set.painter(1.0, s(1)).sweep(&Used::default());
        assert!(set.painter(1.5, s(1)).solids.contains_key(&(1, 0)));
        assert!(set.painter(1.0, s(1)).solids.is_empty());
        // Scales that round to the same thousandth share a painter.
        set.painter(1.5004, s(1));
        assert_eq!(set.len(), 2);

        // At most three: the one used longest ago makes room.
        set.painter(2.0, s(2));
        set.painter(1.0, s(3));
        set.painter(1.25, s(4));
        assert_eq!(set.len(), 3);
        let keys: Vec<u32> = set.painters.iter().map(|(key, ..)| *key).collect();
        assert!(!keys.contains(&1500), "{keys:?}");
        // Unused for ten seconds: dropped with its textures.
        set.painter(1.25, Duration::from_millis(12_500));
        assert_eq!(set.len(), 2, "2.0 was last used at 2 s");
        set.painter(1.25, s(30));
        assert_eq!(set.len(), 1);
        set.clear();
        assert!(set.is_empty());
    }
}
