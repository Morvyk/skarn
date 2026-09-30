//! What clients ask for: the blur region of `ext-background-effect-v1` and of KDE's
//! `org_kde_kwin_blur` (contract §7.1, §7.2), as one per-surface value, [`ClientBlur`].
//!
//! The protocols in [`super::protocol`] only store; this module is where a region becomes a
//! [`BlurShape`] and where the double-buffered state lives. [`BackgroundEffectSurfaceState`] sits
//! in the surface's Smithay cached state, so a request is *pending* until the `wl_surface.commit`
//! it belongs to is applied (after the buffer's blockers, and with the parent for a synchronised
//! subsurface), exactly like the colour description.
//!
//! EFX.8 reads the result with [`client_blur`]: the committed request of a surface, or `None`. Two
//! things are deliberately **not** decided here, because they need state this layer does not have:
//! whether the request is honoured at all (`[blur] enabled`, `client_requests` and the rules'
//! `blur = false | true | "client"`, see [`client_requests_allowed`]), and which surfaces count (the
//! roots of toplevels, layer surfaces and popups; a request on a subsurface is stored and ignored).

use smithay::{
    reexports::wayland_server::{protocol::wl_surface::WlSurface, DisplayHandle},
    utils::{Logical, Rectangle, Size},
    wayland::compositor::{with_states, Cacheable, RectangleKind, RegionAttributes},
};

use super::config::BlurConfig;

/// The most rectangles a region keeps (contract §7.3). A region that resolves to more is replaced by
/// its bounding box: a client cannot make Skarn track an unbounded number of rectangles.
pub const MAX_RECTS: usize = 64;

/// Where a request came from. The ext object wins over KDE's when a surface has both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurSource {
    /// `ext_background_effect_surface_v1`.
    Ext,
    /// `org_kde_kwin_blur`.
    Kde,
}

/// The part of a surface that is asked to be blurred.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlurShape {
    /// The whole surface (KDE's `null` region).
    Whole,
    /// Disjoint rectangles in surface-local coordinates, at most [`MAX_RECTS`], none empty. An
    /// empty list asks for nothing.
    Rects(Vec<Rectangle<i32, Logical>>),
}

impl BlurShape {
    /// The shape of a `wl_region`, copied as it is now: adds and subtracts resolved, in order, into
    /// disjoint rectangles. More than [`MAX_RECTS`] (checked at every step, so that the work stays
    /// bounded too) become their bounding box.
    pub fn from_region(region: &RegionAttributes) -> Self {
        let mut set: Vec<Rectangle<i32, Logical>> = Vec::new();
        for (kind, rect) in &region.rects {
            if rect.is_empty() {
                continue;
            }
            match kind {
                RectangleKind::Add => {
                    let pieces = rect.subtract_rects(set.iter().copied());
                    set.extend(pieces);
                }
                RectangleKind::Subtract => {
                    set = Rectangle::subtract_rects_many(set, [*rect]);
                }
            }
            if set.len() > MAX_RECTS {
                set = vec![bounding_box(&set)];
            }
        }
        BlurShape::Rects(set)
    }

    /// Whether the shape asks for nothing.
    pub fn is_empty(&self) -> bool {
        matches!(self, BlurShape::Rects(rects) if rects.is_empty())
    }
}

/// The bounding box of a list.
fn bounding_box(rects: &[Rectangle<i32, Logical>]) -> Rectangle<i32, Logical> {
    rects.iter().copied().reduce(Rectangle::merge).unwrap_or_default()
}

/// A surface's committed blur request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientBlur {
    /// What to blur.
    pub shape: BlurShape,
    /// Which protocol asked.
    pub source: BlurSource,
}

impl ClientBlur {
    /// A request for `shape`; `None` when it asks for nothing.
    pub fn new(shape: BlurShape, source: BlurSource) -> Option<Self> {
        (!shape.is_empty()).then_some(ClientBlur { shape, source })
    }

    /// The request of a `wl_region` (`None` when the region is empty).
    #[allow(dead_code)] // The protocols build their requests from shapes; only the tests start from a region.
    pub fn from_region(region: &RegionAttributes, source: BlurSource) -> Option<Self> {
        Self::new(BlurShape::from_region(region), source)
    }

    /// The rectangles to blur in a surface of `size`, in surface-local coordinates: clipped to the
    /// surface, empty pieces dropped. The caller converts them to physical pixels with the
    /// surface element's own rounding (`to_physical_precise_round`).
    #[allow(dead_code)] // The backdrops clip to the geometry and the output themselves ([`super::blurred::shape_of`]).
    pub fn rects_in(&self, size: Size<i32, Logical>) -> Vec<Rectangle<i32, Logical>> {
        let surface = Rectangle::from_size(size);
        match &self.shape {
            BlurShape::Whole => Some(surface).filter(|rect| !rect.is_empty()).into_iter().collect(),
            BlurShape::Rects(rects) => rects.iter().filter_map(|rect| rect.intersection(surface)).collect(),
        }
    }
}

/// The double-buffered requests of a surface, one per protocol; a `None` asks for nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackgroundEffectSurfaceState {
    /// `ext_background_effect_surface_v1.set_blur_region` (never [`BlurShape::Whole`]).
    pub ext: Option<BlurShape>,
    /// `org_kde_kwin_blur.commit`.
    pub kde: Option<BlurShape>,
}

impl BackgroundEffectSurfaceState {
    /// What the surface asks for: the ext request, else KDE's.
    pub fn request(&self) -> Option<ClientBlur> {
        let ext = self
            .ext
            .clone()
            .and_then(|shape| ClientBlur::new(shape, BlurSource::Ext));
        ext.or_else(|| {
            self.kde
                .clone()
                .and_then(|shape| ClientBlur::new(shape, BlurSource::Kde))
        })
    }
}

impl Cacheable for BackgroundEffectSurfaceState {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// The committed blur request of `surface` (`None`: nothing asked). Not filtered by policy or by the
/// surface's role: see the module documentation.
pub fn client_blur(surface: &WlSurface) -> Option<ClientBlur> {
    with_states(surface, |states| {
        states
            .cached_state
            .get::<BackgroundEffectSurfaceState>()
            .current()
            .request()
    })
}

/// Whether `ext-background-effect-v1` advertises the `blur` capability: the feature is on and
/// honours clients. The renderer has the same FP16 targets on every output, so one value serves all
/// (contract §7.1). A rule's `blur = "client"` still allows a request where this is false; that is
/// EFX.8's decision, taken per surface.
pub fn client_requests_allowed(config: &BlurConfig) -> bool {
    config.enabled && config.client_requests
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn region(ops: &[(RectangleKind, Rectangle<i32, Logical>)]) -> RegionAttributes {
        RegionAttributes { rects: ops.to_vec() }
    }

    fn rects(shape: BlurShape) -> Vec<Rectangle<i32, Logical>> {
        match shape {
            BlurShape::Rects(rects) => rects,
            BlurShape::Whole => panic!("whole"),
        }
    }

    fn area(rects: &[Rectangle<i32, Logical>]) -> i64 {
        rects.iter().map(|r| r.size.w as i64 * r.size.h as i64).sum()
    }

    fn disjoint(rects: &[Rectangle<i32, Logical>]) -> bool {
        rects
            .iter()
            .enumerate()
            .all(|(i, a)| rects[i + 1..].iter().all(|b| !a.overlaps(*b)))
    }

    #[test]
    fn overlapping_adds_become_disjoint_with_the_union_area() {
        let shape = rects(BlurShape::from_region(&region(&[
            (RectangleKind::Add, rect(0, 0, 10, 10)),
            (RectangleKind::Add, rect(5, 5, 10, 10)),
        ])));
        assert!(disjoint(&shape));
        assert_eq!(area(&shape), 100 + 100 - 25);
    }

    #[test]
    fn a_subtract_carves_a_hole() {
        let shape = rects(BlurShape::from_region(&region(&[
            (RectangleKind::Add, rect(0, 0, 10, 10)),
            (RectangleKind::Subtract, rect(2, 2, 6, 6)),
        ])));
        assert!(disjoint(&shape));
        assert_eq!(area(&shape), 100 - 36);
        assert!(shape.iter().all(|r| !r.overlaps(rect(2, 2, 6, 6))));
    }

    #[test]
    fn order_matters_an_add_after_a_subtract_fills_the_hole() {
        let shape = rects(BlurShape::from_region(&region(&[
            (RectangleKind::Add, rect(0, 0, 10, 10)),
            (RectangleKind::Subtract, rect(0, 0, 10, 10)),
            (RectangleKind::Add, rect(0, 0, 4, 4)),
        ])));
        assert_eq!(area(&shape), 16);
    }

    #[test]
    fn empty_regions_and_empty_rectangles_ask_for_nothing() {
        assert!(BlurShape::from_region(&region(&[])).is_empty());
        assert!(BlurShape::from_region(&region(&[(RectangleKind::Add, rect(3, 3, 0, 9))])).is_empty());
        assert!(ClientBlur::from_region(&region(&[]), BlurSource::Ext).is_none());
        let carved = region(&[
            (RectangleKind::Add, rect(0, 0, 4, 4)),
            (RectangleKind::Subtract, rect(-1, -1, 9, 9)),
        ]);
        assert!(BlurShape::from_region(&carved).is_empty());
    }

    #[test]
    fn a_hundred_thousand_rectangles_are_bounded() {
        // Disjoint cells: 100 000 of them cannot be kept one by one.
        let ops: Vec<_> = (0..100_000)
            .map(|i| (RectangleKind::Add, rect((i % 500) * 4, (i / 500) * 4, 2, 2)))
            .collect();
        let shape = rects(BlurShape::from_region(&region(&ops)));
        assert!(shape.len() <= MAX_RECTS, "{}", shape.len());
        // What is left covers every cell.
        assert!(shape.iter().any(|r| r.contains_rect(rect(0, 0, 2, 2))));
        assert!(shape.iter().any(|r| r.contains_rect(rect(499 * 4, 199 * 4, 2, 2))));
    }

    #[test]
    fn exactly_the_limit_is_kept_exactly() {
        let cells = |n: i32| {
            region(
                &(0..n)
                    .map(|i| (RectangleKind::Add, rect(i * 4, 0, 2, 2)))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(rects(BlurShape::from_region(&cells(MAX_RECTS as i32))).len(), MAX_RECTS);
        let over = rects(BlurShape::from_region(&cells(MAX_RECTS as i32 + 1)));
        assert_eq!(over, [rect(0, 0, MAX_RECTS as i32 * 4 + 2, 2)]);
    }

    #[test]
    fn rects_are_clipped_to_the_surface() {
        let blur = ClientBlur::new(
            BlurShape::Rects(vec![rect(-5, -5, 10, 10), rect(90, 40, 30, 30), rect(200, 200, 5, 5)]),
            BlurSource::Ext,
        )
        .unwrap();
        assert_eq!(
            blur.rects_in((100, 50).into()),
            [rect(0, 0, 5, 5), rect(90, 40, 10, 10)]
        );
        let whole = ClientBlur::new(BlurShape::Whole, BlurSource::Kde).unwrap();
        assert_eq!(whole.rects_in((100, 50).into()), [rect(0, 0, 100, 50)]);
        assert!(whole.rects_in((0, 0).into()).is_empty());
    }

    #[test]
    fn the_ext_request_wins_over_kde() {
        let mut state = BackgroundEffectSurfaceState::default();
        assert_eq!(state.request(), None);
        state.kde = Some(BlurShape::Whole);
        assert_eq!(state.request().unwrap().source, BlurSource::Kde);
        state.ext = Some(BlurShape::Rects(vec![rect(0, 0, 1, 1)]));
        let request = state.request().unwrap();
        assert_eq!(request.source, BlurSource::Ext);
        assert_eq!(request.shape, BlurShape::Rects(vec![rect(0, 0, 1, 1)]));
    }

    #[test]
    fn the_capability_follows_enabled_and_client_requests() {
        let mut config = BlurConfig::default();
        assert!(client_requests_allowed(&config));
        config.client_requests = false;
        assert!(!client_requests_allowed(&config));
        config.client_requests = true;
        config.enabled = false;
        assert!(!client_requests_allowed(&config));
    }
}
