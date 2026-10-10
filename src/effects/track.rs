//! What tracking a backdrop is made of (contract §5.2, §5.3): the elements beneath it, moved to
//! the origin of the region the blur holds ([`Beneath`]), and the arithmetic of turning the damage
//! found there into the backdrop's own ([`expand_damage`]).
//!
//! Smithay's damage trackers answer "what changed" for a list of elements; they are asked here
//! about the *tail* of the display's list (the elements behind one backdrop) in a static mode of
//! the region's size, which is why the tail is fed relocated by the region's corner: `S` is
//! drawn at its own origin, and a probe and a painter that both see the same relocated list agree
//! on what changed.

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size, Transform},
};

use super::backdrop::{bounding_box, MAX_SHAPE_RECTS};
use crate::{
    backend::render_elements::SkarnRenderElement,
    render::{VulkanError, VulkanFrame, VulkanRenderer},
};

/// An element of the list seen from a region whose top-left corner is `offset`: the same element
/// drawn `offset` further to the top-left, which is where it lands in `S`.
#[derive(Clone, Copy, Debug)]
pub struct Beneath<'a> {
    element: &'a SkarnRenderElement,
    offset: Point<i32, Physical>,
}

impl<'a> Beneath<'a> {
    /// `element` relocated by `-offset`.
    pub fn new(element: &'a SkarnRenderElement, offset: Point<i32, Physical>) -> Self {
        Beneath { element, offset }
    }
}

impl Element for Beneath<'_> {
    fn id(&self) -> &Id {
        self.element.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.element.current_commit()
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.element.location(scale) - self.offset
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.element.src()
    }

    fn transform(&self) -> Transform {
        self.element.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        let mut geometry = self.element.geometry(scale);
        geometry.loc -= self.offset;
        geometry
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        self.element.damage_since(scale, commit)
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        self.element.opaque_regions(scale)
    }

    fn alpha(&self) -> f32 {
        self.element.alpha()
    }

    fn kind(&self) -> Kind {
        // `S` is a texture of its own: nothing in it is a plane candidate.
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for Beneath<'_> {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        // A rounded clip is in the list's coordinates, like the element: it moves with it.
        let offset = self.offset;
        match self.element {
            SkarnRenderElement::Surface(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Texture(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Solid(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Thumbnail(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Physical(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Shadow(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            SkarnRenderElement::Backdrop(e) => e.draw_moved(frame, src, dst, damage, opaque_regions, offset),
            other => other.draw(frame, src, dst, damage, opaque_regions, cache),
        }
    }

    fn underlying_storage(&self, _renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// The elements of `elements[start..]` that can show in `region`, relocated to its corner: the
/// beneath list of a backdrop. Pads (elements that draw nothing, [`crate::backend::padding`]), the
/// elements `skip` names (the backdrops of the job itself) and elements off the region are left
/// out, which bounds the work of a probe to what overlaps.
pub fn beneath<'a>(
    elements: &'a [SkarnRenderElement],
    start: usize,
    region: Rectangle<i32, Physical>,
    scale: Scale<f64>,
    skip: &[Id],
) -> Vec<Beneath<'a>> {
    elements
        .iter()
        .skip(start)
        .filter(|element| !matches!(element, SkarnRenderElement::Pad(_)))
        .filter(|element| !skip.contains(element.id()))
        .filter(|element| element.geometry(scale).overlaps(region))
        .map(|element| Beneath::new(element, region.loc))
        .collect()
}

/// `rect` grown by `by` on every side.
pub fn grow(rect: Rectangle<i32, Physical>, by: i32) -> Rectangle<i32, Physical> {
    Rectangle::new(
        (rect.loc.x - by, rect.loc.y - by).into(),
        (rect.size.w + 2 * by, rect.size.h + 2 * by).into(),
    )
}

/// The damage of a backdrop whose beneath list changed by `beneath` (output coordinates): every
/// rectangle grown by the plan's `reach` and clipped to the `shape` (contract §5.3). A pixel of the
/// blurred picture depends only on the scene within `reach`, and outside `beneath` the scene is
/// unchanged, so this is exactly what changed.
///
/// Rectangles contained in another are dropped; more than [`MAX_SHAPE_RECTS`] are replaced by
/// their bounding box (clipped to the shape's own): the frame damage stays bounded.
pub fn expand_damage(
    beneath: &[Rectangle<i32, Physical>],
    reach: i32,
    shape: &[Rectangle<i32, Physical>],
) -> Vec<Rectangle<i32, Physical>> {
    let mut out: Vec<Rectangle<i32, Physical>> = Vec::new();
    for changed in beneath.iter().filter(|rect| !rect.is_empty()) {
        let grown = grow(*changed, reach);
        for part in shape {
            if let Some(clipped) = grown.intersection(*part).filter(|rect| !rect.is_empty()) {
                out.push(clipped);
            }
        }
    }
    tidy(out, shape)
}

/// `rects` without the ones another contains (or repeats); more than [`MAX_SHAPE_RECTS`] become their
/// bounding box, clipped to `shape`.
pub fn tidy(rects: Vec<Rectangle<i32, Physical>>, shape: &[Rectangle<i32, Physical>]) -> Vec<Rectangle<i32, Physical>> {
    let mut kept: Vec<Rectangle<i32, Physical>> = Vec::with_capacity(rects.len());
    for (i, rect) in rects.iter().enumerate() {
        let hidden = rects
            .iter()
            .enumerate()
            .any(|(j, other)| j != i && other.contains_rect(*rect) && (*other != *rect || j < i));
        if !hidden && !rect.is_empty() {
            kept.push(*rect);
        }
    }
    if kept.len() > MAX_SHAPE_RECTS {
        let hull = bounding_box(&kept);
        let clipped: Vec<_> = shape.iter().filter_map(|part| hull.intersection(*part)).collect();
        return vec![bounding_box(&clipped)];
    }
    kept
}

/// The size of the images a region of `size` is given: each side rounded up to a multiple of
/// [`BUCKET`], so that an interactive resize allocates once per bucket and not once per pixel
/// (contract §4.8). A multiple of 128 is also a multiple of `2^levels` for every level a plan
/// has.
pub fn bucket(size: Size<i32, Physical>) -> Size<i32, Physical> {
    let round = |n: i32| (n.max(1) + BUCKET - 1) / BUCKET * BUCKET;
    Size::from((round(size.w), round(size.h)))
}

/// The granularity of the image sizes.
pub const BUCKET: i32 = 128;

/// The area of `size` in pixels.
pub fn area(size: Size<i32, Physical>) -> i64 {
    i64::from(size.w.max(0)) * i64::from(size.h.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn damage_is_grown_by_the_reach_and_clipped_to_the_shape() {
        let shape = [rect(100, 100, 300, 200)];
        // A 200 x 100 change in the middle of the shape: 2 * R more on each axis.
        let changed = [rect(200, 150, 200, 100)];
        for reach in [8, 20, 39] {
            let grown = expand_damage(&changed, reach, &shape);
            assert_eq!(
                grown,
                [rect(200 - reach, 150 - reach, 200 + 2 * reach, 100 + 2 * reach)
                    .intersection(shape[0])
                    .unwrap()]
            );
        }
        // Clipped to the shape on the sides it reaches out of.
        let grown = expand_damage(&[rect(90, 90, 20, 20)], 20, &shape);
        assert_eq!(grown, [rect(100, 100, 30, 30)]);
        // A change further away than the reach touches nothing.
        assert!(expand_damage(&[rect(0, 0, 10, 10)], 20, &shape).is_empty());
        assert!(expand_damage(&[], 20, &shape).is_empty());
    }

    #[test]
    fn a_shape_of_several_rectangles_is_damaged_where_the_reach_touches_each() {
        let shape = [rect(0, 0, 100, 100), rect(300, 0, 100, 100)];
        let grown = expand_damage(&[rect(80, 40, 10, 10)], 30, &shape);
        assert_eq!(grown, [rect(50, 10, 50, 70)]);
        let both = expand_damage(&[rect(90, 40, 10, 10), rect(310, 40, 10, 10)], 15, &shape);
        assert_eq!(both, [rect(75, 25, 25, 40), rect(300, 25, 35, 40)]);
    }

    #[test]
    fn contained_rectangles_are_dropped_and_too_many_become_their_hull() {
        let shape = [rect(0, 0, 1000, 1000)];
        let grown = expand_damage(&[rect(100, 100, 100, 100), rect(120, 120, 10, 10)], 0, &shape);
        assert_eq!(grown, [rect(100, 100, 100, 100)]);
        // The same rectangle twice is one.
        assert_eq!(
            expand_damage(&[rect(1, 1, 5, 5), rect(1, 1, 5, 5)], 0, &shape),
            [rect(1, 1, 5, 5)]
        );
        // Seventeen scattered rectangles: their bounding box.
        let scattered: Vec<_> = (0..17).map(|i| rect(i * 50, i * 50, 10, 10)).collect();
        let grown = expand_damage(&scattered, 0, &shape);
        assert_eq!(grown, [rect(0, 0, 810, 810)]);
    }

    #[test]
    fn buckets_round_each_side_up() {
        let size = |w, h| Size::<i32, Physical>::from((w, h));
        assert_eq!(bucket(size(1, 1)), size(128, 128));
        assert_eq!(bucket(size(128, 129)), size(128, 256));
        assert_eq!(bucket(size(3840, 2160)), size(3840, 2176));
        // A resize within a bucket needs no new allocation.
        assert_eq!(bucket(size(600, 400)), bucket(size(640, 500)));
    }
}
