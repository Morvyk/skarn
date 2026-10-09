//! A transform over output pixels for animated elements: a scale about one rectangle onto
//! another, with an opacity ([`Xf`]).
//!
//! The animations ([`crate::anim`]) draw elements the layout placed at their final place somewhere
//! else: a window growing from 90 % of its frame, a minimized one on its way to the panel's button, a
//! workspace sliding in. The map is one affine function of x and of y, so every element of a window
//! (its surfaces, titlebar, border, shadow) goes where the window's rectangle goes, and the map
//! is applied to an element's *edges*, rounded, rather than to its location and size separately:
//! two elements that touch before the map touch after it too, at any scale factor, whatever the
//! output's fractional scale does to the rounding.

use smithay::utils::{Physical, Point, Rectangle};

/// The size ratio below which a map counts as a pure move (the edges then keep their sizes).
const UNIT: f64 = 1e-4;

/// A map from output pixels to output pixels and an opacity multiplier.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Xf {
    /// The rectangle the map is about.
    pub src: Rectangle<f64, Physical>,
    /// Where `src` lands.
    pub dst: Rectangle<f64, Physical>,
    /// Multiplies the opacity of everything drawn through the map.
    pub alpha: f32,
}

impl Xf {
    /// `src` shown as `dst` at opacity `alpha`.
    pub fn new(src: Rectangle<f64, Physical>, dst: Rectangle<f64, Physical>, alpha: f32) -> Xf {
        Xf { src, dst, alpha }
    }

    /// Only the opacity changes.
    pub fn fade(reference: Rectangle<f64, Physical>, alpha: f32) -> Xf {
        Xf::new(reference, reference, alpha)
    }

    /// `reference` moved by `by`.
    pub fn shift(reference: Rectangle<f64, Physical>, by: Point<f64, Physical>, alpha: f32) -> Xf {
        Xf::new(reference, Rectangle::new(reference.loc + by, reference.size), alpha)
    }

    fn ratio(dst: f64, src: f64) -> f64 {
        if src > 0.0 && dst.is_finite() {
            dst / src
        } else {
            1.0
        }
    }

    /// The horizontal size ratio.
    pub fn sx(&self) -> f64 {
        Xf::ratio(self.dst.size.w, self.src.size.w)
    }

    /// The vertical size ratio.
    pub fn sy(&self) -> f64 {
        Xf::ratio(self.dst.size.h, self.src.size.h)
    }

    /// Whether sizes are kept (a move and/or a fade).
    pub fn keeps_size(&self) -> bool {
        (self.sx() - 1.0).abs() < UNIT && (self.sy() - 1.0).abs() < UNIT
    }

    /// Whether the map changes nothing at all.
    pub fn is_identity(&self) -> bool {
        self.keeps_size()
            && (self.dst.loc.x - self.src.loc.x).abs() < 0.5
            && (self.dst.loc.y - self.src.loc.y).abs() < 0.5
            && self.alpha >= 1.0
    }

    /// The ratio corner radii and blur sigmas scale by.
    pub fn mean_scale(&self) -> f32 {
        ((self.sx() + self.sy()) / 2.0) as f32
    }

    fn x(&self, v: f64) -> f64 {
        self.dst.loc.x + (v - self.src.loc.x) * self.sx()
    }

    fn y(&self, v: f64) -> f64 {
        self.dst.loc.y + (v - self.src.loc.y) * self.sy()
    }

    /// Where `rect` goes. Edges are mapped and rounded, not the location and the size, except for
    /// a move, which keeps every size and moves by whole pixels.
    pub fn map_rect(&self, rect: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        if self.keeps_size() {
            let dx = (self.dst.loc.x - self.src.loc.x).round() as i32;
            let dy = (self.dst.loc.y - self.src.loc.y).round() as i32;
            return Rectangle::new((rect.loc.x + dx, rect.loc.y + dy).into(), rect.size);
        }
        let x0 = self.x(f64::from(rect.loc.x)).round() as i32;
        let y0 = self.y(f64::from(rect.loc.y)).round() as i32;
        let x1 = self.x(f64::from(rect.loc.x + rect.size.w)).round() as i32;
        let y1 = self.y(f64::from(rect.loc.y + rect.size.h)).round() as i32;
        Rectangle::new((x0, y0).into(), ((x1 - x0).max(0), (y1 - y0).max(0)).into())
    }

    /// The part of `rect` (relative to its element) that `damage` covers after the map: the
    /// damage scaled by the map's ratios, outwards to whole pixels.
    pub fn map_damage(&self, damage: Rectangle<i32, Physical>) -> Rectangle<i32, Physical> {
        if self.keeps_size() {
            return damage;
        }
        let (sx, sy) = (self.sx(), self.sy());
        let x0 = (f64::from(damage.loc.x) * sx).floor() as i32;
        let y0 = (f64::from(damage.loc.y) * sy).floor() as i32;
        let x1 = (f64::from(damage.loc.x + damage.size.w) * sx).ceil() as i32;
        let y1 = (f64::from(damage.loc.y + damage.size.h) * sy).ceil() as i32;
        Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn ri(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_move_keeps_every_size() {
        let xf = Xf::shift(r(0.0, 0.0, 100.0, 100.0), (10.4, -3.6).into(), 1.0);
        assert!(xf.keeps_size());
        assert_eq!(xf.map_rect(ri(5, 5, 33, 17)), ri(15, 1, 33, 17));
    }

    #[test]
    fn touching_elements_still_touch_after_a_scale() {
        // 3 elements side by side, at a fractional factor.
        let xf = Xf::new(r(0.0, 0.0, 1000.0, 500.0), r(50.0, 25.0, 900.0, 450.0), 1.0);
        let a = xf.map_rect(ri(0, 0, 333, 500));
        let b = xf.map_rect(ri(333, 0, 334, 500));
        let c = xf.map_rect(ri(667, 0, 333, 500));
        assert_eq!(a.loc.x + a.size.w, b.loc.x);
        assert_eq!(b.loc.x + b.size.w, c.loc.x);
        assert_eq!(a.loc.x, 50);
        assert_eq!(c.loc.x + c.size.w, 950);
    }

    #[test]
    fn the_source_rectangle_lands_on_the_destination() {
        let xf = Xf::new(r(100.0, 100.0, 400.0, 300.0), r(150.0, 130.0, 200.0, 150.0), 0.5);
        assert_eq!(xf.map_rect(ri(100, 100, 400, 300)), ri(150, 130, 200, 150));
        assert!((xf.mean_scale() - 0.5).abs() < 1e-6);
    }

    #[test]
    fn an_empty_source_does_not_divide_by_zero() {
        let xf = Xf::new(r(0.0, 0.0, 0.0, 0.0), r(10.0, 10.0, 50.0, 50.0), 1.0);
        assert_eq!(xf.sx(), 1.0);
        let _ = xf.map_rect(ri(0, 0, 10, 10));
    }

    #[test]
    fn identity_is_recognised() {
        assert!(Xf::fade(r(0.0, 0.0, 10.0, 10.0), 1.0).is_identity());
        assert!(!Xf::fade(r(0.0, 0.0, 10.0, 10.0), 0.9).is_identity());
    }

    #[test]
    fn damage_scales_outwards() {
        let xf = Xf::new(r(0.0, 0.0, 100.0, 100.0), r(0.0, 0.0, 50.0, 50.0), 1.0);
        assert_eq!(xf.map_damage(ri(1, 1, 3, 3)), ri(0, 0, 2, 2));
    }
}
