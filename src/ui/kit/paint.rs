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
//! shows (text, font, colour, width, scale; icon and size; glyph, size and colour), so the same
//! content is the same element in every frame. Laying an unchanged dialog out again and painting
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

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

use smithay::{
    backend::renderer::element::{
        memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
        texture::{TextureRenderBuffer, TextureRenderElement},
        Kind,
    },
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
};
use tracing::warn;

use super::{Align, Font, Frame, Prim, PrimKey, Rect, ThumbKey};
use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    color::{ImageDescription, OutputColorState},
    decor::{
        buttons::{render_glyph, Glyph},
        physical_rect,
        text::FontSpec,
        Decorations, IconSource, Image, Rgba, SolidPart,
    },
    render::{CornerClip, VulkanRenderer, VulkanTexture},
};

/// A live picture: the damage-tracked texture, whose logical space is its pixel space (buffer
/// scale 1, upright), and its size in pixels.
#[derive(Clone, Copy, Debug)]
pub struct ThumbImage<'a> {
    pub buffer: &'a TextureRenderBuffer<VulkanTexture>,
    pub size: Size<i32, Physical>,
}

/// Where the painter finds the pictures of [`Prim::Thumb`]s.
pub trait ThumbSource {
    /// The picture for `key`, or `None` while there is none (the slot shows its placeholder).
    fn thumbnail(&self, key: ThumbKey) -> Option<ThumbImage<'_>>;
}

/// No pictures at all: every slot shows its placeholder.
// For dialogs without live pictures, which do not exist yet.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Default)]
pub struct NoThumbnails;

impl ThumbSource for NoThumbnails {
    fn thumbnail(&self, _key: ThumbKey) -> Option<ThumbImage<'_>> {
        None
    }
}

/// A rasterised texture and its size in pixels.
#[derive(Clone, Debug)]
struct Texture {
    buffer: MemoryRenderBuffer,
    size: Size<i32, Physical>,
}

impl Texture {
    fn new(image: &Image) -> Texture {
        Texture {
            buffer: image.to_memory_buffer(1),
            size: Size::from((image.width as i32, image.height as i32)),
        }
    }
}

/// What a text texture depends on: the text, the font size (physical, in 1/64 px) and weight,
/// the colour, the width available (physical pixels), the output scale (in 1/1000) and the
/// decorations' generation (the font family).
type TextKey = (String, u32, bool, Rgba, u32, u32, u64);

/// A decoded icon and the source it was decoded from (compared on every use: the key is only
/// a hash of it).
struct CachedIcon {
    source: IconSource,
    texture: Option<Texture>,
}

/// Turns frames into render elements, keeping every element's identity from one paint to the
/// next (see the module documentation). One painter paints one frame at a time: what a paint
/// does not use is dropped.
#[derive(Default)]
pub struct Painter {
    solids: HashMap<PrimKey, SolidPart>,
    /// Text textures (`None`: nothing could be drawn, cached too).
    texts: HashMap<TextKey, Option<Texture>>,
    /// Icons by (hash of the source, size in pixels, decorations generation).
    icons: HashMap<(u64, u32, u64), CachedIcon>,
    /// Glyphs by (glyph, size in pixels, colour).
    glyphs: HashMap<(Glyph, u32, Rgba), Texture>,
}

impl std::fmt::Debug for Painter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Painter")
            .field("solids", &self.solids.len())
            .field("texts", &self.texts.len())
            .field("icons", &self.icons.len())
            .field("glyphs", &self.glyphs.len())
            .finish()
    }
}

/// What one paint used, for the sweep afterwards.
#[derive(Default)]
struct Used {
    solids: HashSet<PrimKey>,
    texts: HashSet<TextKey>,
    icons: HashSet<(u64, u32, u64)>,
    glyphs: HashSet<(Glyph, u32, Rgba)>,
}

impl Painter {
    /// A painter with empty caches.
    pub fn new() -> Painter {
        Painter::default()
    }

    /// The render elements of `frame` with the card's top-left corner at `origin` (logical,
    /// relative to the output), front to back, for an output at `scale` in the colour state
    /// `output_color`. Pictures come from `thumbs`; fonts, icons and the text renderer from
    /// `deco`.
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
        let sf = scale.x.max(0.1);
        let mut used = Used::default();
        let mut elements = Vec::with_capacity(frame.prims.len());
        let texture = |element: MemoryRenderBufferRenderElement<VulkanRenderer>| {
            SkarnRenderElement::Texture(ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color))
        };
        for prim in &frame.prims {
            let clip = prim.clip().map(|clip| physical_rect(origin, clip, scale));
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
                    let part = self.solids.entry(*key).or_insert_with(SolidPart::new);
                    part.update(visible.size, color.to_color32f());
                    let corner = corner_clip(physical_rect(origin, *rect, scale), radii, sf);
                    elements.push(SkarnRenderElement::Solid(
                        ColorManaged::new(
                            part.element(origin, visible, scale),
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
                    let area = physical_rect(origin, *rect, scale);
                    let Some(rendered) = self.text(deco, text, *font, *color, area.size.w, sf, &mut used) else {
                        continue;
                    };
                    let (logical, size) = fit_up(rendered.size, sf);
                    let dest = align_in(area, size, *align);
                    if let Some(placement) = place(dest, logical, rendered.size, clip, sf) {
                        match placement.memory_element(renderer, &rendered.buffer) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a dialog's text: {err}"),
                        }
                    }
                }
                Prim::Icon { rect, source, .. } => {
                    let (area, logical) = square(origin, *rect, scale);
                    let Some(icon) = self.icon(deco, source, area.size.w as u32, &mut used) else {
                        continue;
                    };
                    if let Some(placement) = place(area, logical, icon.size, clip, sf) {
                        match placement.memory_element(renderer, &icon.buffer) {
                            Ok(element) => elements.push(texture(element)),
                            Err(err) => warn!("cannot draw a dialog's icon: {err}"),
                        }
                    }
                }
                Prim::Glyph { rect, glyph, color, .. } => {
                    let (area, logical) = square(origin, *rect, scale);
                    let glyph = self.glyph(*glyph, area.size.w as u32, *color, &mut used);
                    if let Some(placement) = place(area, logical, glyph.size, clip, sf) {
                        match placement.memory_element(renderer, &glyph.buffer) {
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
                    let slot = physical_rect(origin, *rect, scale);
                    let Some(picture) = thumbs.thumbnail(*source) else {
                        // No picture yet: the placeholder, 40 % of the slot (at most 48 px).
                        let side = ((rect.size.w.min(rect.size.h) as f64 * 0.4).round() as i32).min(48);
                        let r = super::centred(*rect, (side, side).into());
                        let (area, logical) = square(origin, r, scale);
                        let glyph = self.glyph(*placeholder, area.size.w as u32, *color, &mut used);
                        if let Some(placement) = place(area, logical, glyph.size, clip, sf) {
                            match placement.memory_element(renderer, &glyph.buffer) {
                                Ok(element) => elements.push(texture(element)),
                                Err(err) => warn!("cannot draw a thumbnail placeholder: {err}"),
                            }
                        }
                        continue;
                    };
                    let dest = fit_picture(slot, picture.size, sf);
                    let logical = logical_for(dest.size, sf);
                    if let Some(placement) = place(dest, logical, picture.size, clip, sf) {
                        let element = TextureRenderElement::from_texture_render_buffer(
                            placement.location.to_f64(),
                            picture.buffer,
                            None,
                            Some(placement.src),
                            Some(placement.size),
                            Kind::Unspecified,
                        );
                        elements.push(SkarnRenderElement::Thumbnail(
                            ColorManaged::new(element, ImageDescription::SDR_SRGB, output_color)
                                .with_corner(corner_clip(dest, radii, sf)),
                        ));
                    }
                }
            }
        }
        self.sweep(&used);
        elements.reverse();
        elements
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
        let spec = FontSpec {
            family: deco.font_spec(sf).family,
            size_px,
            bold: font.bold,
        };
        let rendered = deco
            .text_renderer()
            .and_then(|renderer| renderer.render(text, &spec, max_width as u32, color))
            .map(|image| {
                // Padded to a size an element can have at this scale, so it is drawn 1:1.
                let (_, size) = fit_up(Size::from((image.width as i32, image.height as i32)), sf);
                Texture::new(&pad(&image, size))
            });
        self.texts.insert(key.clone(), rendered.clone());
        used.texts.insert(key);
        rendered
    }

    /// The texture of the icon `source` for a slot of `size_px` pixels.
    fn icon(&mut self, deco: &mut Decorations, source: &IconSource, size_px: u32, used: &mut Used) -> Option<Texture> {
        let key = (icon_hash(source), size_px, deco.generation());
        used.icons.insert(key);
        if let Some(cached) = self.icons.get(&key).filter(|cached| cached.source == *source) {
            return cached.texture.clone();
        }
        let texture = deco
            .icon(source, size_px)
            .filter(|image| !image.is_empty())
            .map(|image| Texture::new(&image));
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

    /// Drops everything the last paint did not use.
    fn sweep(&mut self, used: &Used) {
        self.solids.retain(|key, _| used.solids.contains(key));
        self.texts.retain(|key, _| used.texts.contains(key));
        self.icons.retain(|key, _| used.icons.contains(key));
        self.glyphs.retain(|key, _| used.glyphs.contains(key));
    }
}

/// A hash of an icon source: its names and the identity of its pixel buffers (the loader and
/// the toplevel icon protocol hand out shared images, and the cache entry keeps them alive,
/// so an address is not reused while the entry exists).
fn icon_hash(source: &IconSource) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.name.hash(&mut hasher);
    source.app_id.hash(&mut hasher);
    for (size, image) in &source.buffers {
        size.hash(&mut hasher);
        (Arc::as_ptr(image) as usize).hash(&mut hasher);
    }
    hasher.finish()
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

/// The rounded-corner clip of a primitive whose whole rectangle is `rect` (physical).
fn corner_clip(rect: Rectangle<i32, Physical>, radii: &[f32; 4], sf: f64) -> Option<CornerClip> {
    let radii = radii.map(|radius| radius * sf as f32);
    Some(CornerClip { rect, radii }).filter(CornerClip::rounds)
}

/// The physical square centred in `rect` whose side is the physical length of the rectangle's
/// shorter side, and that side in logical pixels.
fn square(
    origin: Point<i32, Logical>,
    rect: Rect,
    scale: Scale<f64>,
) -> (Rectangle<i32, Physical>, Size<i32, Logical>) {
    let area = physical_rect(origin, rect, scale);
    let side = rect.size.w.min(rect.size.h).max(1);
    let px = physical_len(side, scale.x).max(1);
    let at = (area.loc.x + (area.size.w - px) / 2, area.loc.y + (area.size.h - px) / 2);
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
    ) -> Result<MemoryRenderBufferRenderElement<VulkanRenderer>, crate::render::VulkanError> {
        MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            self.location.to_f64(),
            buffer,
            None,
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
    let Some(clip) = clip else {
        return Some(Placement {
            location: dest.loc,
            src: full,
            size: logical,
        });
    };
    let clip_end = (clip.loc.x + clip.size.w, clip.loc.y + clip.size.h);
    let (x, w, lw) = crop_axis(dest.loc.x, dest.size.w, logical.w, clip.loc.x, clip_end.0, sf)?;
    let (y, h, lh) = crop_axis(dest.loc.y, dest.size.h, logical.h, clip.loc.y, clip_end.1, sf)?;
    // Texture pixels per physical pixel of the destination.
    let ratio = (
        f64::from(texture.w) / f64::from(dest.size.w.max(1)),
        f64::from(texture.h) / f64::from(dest.size.h.max(1)),
    );
    Some(Placement {
        location: (x, y).into(),
        src: Rectangle::new(
            (f64::from(x - dest.loc.x) * ratio.0, f64::from(y - dest.loc.y) * ratio.1).into(),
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
        };
        let same = a.clone();
        let other = IconSource {
            buffers: vec![(1, Arc::new(Image::new(1, 1)))],
            ..a.clone()
        };
        assert_eq!(icon_hash(&a), icon_hash(&same));
        assert_ne!(icon_hash(&a), icon_hash(&other));
        assert_ne!(icon_hash(&a), icon_hash(&IconSource::default()));
    }
}
