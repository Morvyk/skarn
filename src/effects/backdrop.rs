//! The backdrop in the element list (contract §4.7): [`BackdropRequest`], what a list builder asks
//! for, and [`BackdropElement`], the element that draws the blurred picture of what is behind a
//! surface.
//!
//! The element is a plain textured quad of `B`, the half-resolution result of the blur chain
//! (`crate::render::blur`), drawn through Smithay's damage tracker like any other element: per damage
//! rectangle, with buffer age, with opaque-region culling, and without ever reading the
//! framebuffer it is drawn into. Everything that makes it cheap lives outside it, in
//! [`super::context::BlurContext`], which keeps the picture current and tells the element what
//! changed through the [`BackdropState`] they share:
//!
//! * the **damage** is the damage of everything beneath the backdrop, grown by the plan's reach and
//!   clipped to its shape (§5.3), kept in a [`DamageBag`] of output coordinates so that a tracker of
//!   any buffer age asks the same question ([`Element::damage_since`]);
//! * the **texture** is `B` once a chain has run, and what the element draws from; until then the
//!   element is invisible and claims no opaque area, so what is beneath still shows (a blur whose
//!   first job was deferred by the per-turn budget is a window over the unblurred scene, never a
//!   hole).

use std::{cell::RefCell, rc::Rc};

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageBag, DamageSet, OpaqueRegions},
    },
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale},
};

use crate::{
    color::ImageDescription,
    render::{
        blur::{BlurLook, BlurPlan},
        VulkanError, VulkanFrame, VulkanRenderer, VulkanTexture,
    },
};

use super::rules::BlurParams;

/// The most rectangles a backdrop's shape has (contract §4.5).
pub const MAX_SHAPE_RECTS: usize = 16;

/// How many entries the damage bag keeps: deeper than any swapchain's age.
const DAMAGE_DEPTH: usize = 16;

/// What a list builder asks for: a backdrop behind a surface's elements.
#[derive(Clone, Debug)]
pub struct BackdropRequest {
    /// Stable per surface (`Id::from_wayland_resource` of a window's or layer's root surface, the
    /// panel surface's own key): the backdrop keeps its element id, damage and cache with it.
    pub owner: Id,
    /// The part of the output to blur, physical pixels of the list, already clipped to the
    /// surface and to the output; at most [`MAX_SHAPE_RECTS`] disjoint rectangles.
    pub shape: Vec<Rectangle<i32, Physical>>,
    /// The parameters after the rules: the size, the passes, the look and `xray`.
    pub params: BlurParams,
    /// The element alpha: 1.0 for a window or a layer, the transition's opacity for a popup that
    /// fades in (its backdrop fades with it).
    pub alpha: f32,
}

/// The bounding box of `rects`; empty when there is none.
pub fn bounding_box(rects: &[Rectangle<i32, Physical>]) -> Rectangle<i32, Physical> {
    rects.iter().copied().reduce(Rectangle::merge).unwrap_or_default()
}

/// What the context and the element share: the damage and the picture.
#[derive(Debug)]
pub struct BackdropState {
    /// The damage of the backdrop in output coordinates, one entry per commit.
    damage: DamageBag<i32, Physical>,
    /// `B`, once a chain has run for this backdrop.
    texture: Option<VulkanTexture>,
    /// A chain has run: the picture is what shows (a fake GPU has no texture but has a picture).
    ready: bool,
    /// The top-left corner of the region `S` holds, in output coordinates: where `B`'s origin is.
    origin: Point<i32, Physical>,
}

impl Default for BackdropState {
    fn default() -> Self {
        BackdropState {
            damage: DamageBag::new(DAMAGE_DEPTH),
            texture: None,
            ready: false,
            origin: Point::default(),
        }
    }
}

impl BackdropState {
    /// Adds `damage` (output coordinates) as one commit; nothing at all moves the commit counter
    /// when it is empty, which is what makes a cache hit free.
    pub fn add_damage(&mut self, damage: impl IntoIterator<Item = Rectangle<i32, Physical>>) {
        self.damage.add(damage);
    }

    /// Forgets the history: the next tracker to ask redraws the whole element.
    pub fn reset_damage(&mut self) {
        self.damage.reset();
    }

    /// Shows `texture` (level 1 of a chain run over the region at `origin`).
    pub fn publish(&mut self, texture: Option<VulkanTexture>, origin: Point<i32, Physical>) {
        self.texture = texture;
        self.ready = true;
        self.origin = origin;
    }

    /// Forgets the picture: the element draws nothing until the next chain.
    pub fn withdraw(&mut self) {
        self.texture = None;
        self.ready = false;
    }

    /// Whether a picture can be drawn.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The current commit of the damage bag.
    pub fn commit(&self) -> CommitCounter {
        self.damage.current_commit()
    }

    /// The damage (output coordinates) newer than `commit`, `None` when the bag no longer knows.
    pub fn damage_since(&self, commit: Option<CommitCounter>) -> Option<Vec<Rectangle<i32, Physical>>> {
        self.damage.damage_since(commit).map(|set| set.into_iter().collect())
    }
}

/// The element that draws a blurred backdrop.
#[derive(Debug)]
pub struct BackdropElement {
    /// The element's id, stable per owner.
    id: Id,
    /// The surface the backdrop belongs to.
    owner: Id,
    /// The bounding box of the shape.
    geometry: Rectangle<i32, Physical>,
    shape: Vec<Rectangle<i32, Physical>>,
    alpha: f32,
    params: BlurParams,
    look: BlurLook,
    plan: BlurPlan,
    /// The working state the picture is tagged with.
    working: ImageDescription,
    state: Rc<RefCell<BackdropState>>,
}

impl BackdropElement {
    /// The element of `request` with its stable `id`, sharing `state` with the context; `plan` is
    /// the blur plan for the list's scale and `working` the description of the picture.
    pub(crate) fn new(
        id: Id,
        request: BackdropRequest,
        plan: BlurPlan,
        working: ImageDescription,
        state: Rc<RefCell<BackdropState>>,
    ) -> BackdropElement {
        let look = look_of(&request.params);
        BackdropElement {
            id,
            owner: request.owner,
            geometry: bounding_box(&request.shape),
            shape: request.shape,
            alpha: request.alpha,
            params: request.params,
            look,
            plan,
            working,
            state,
        }
    }

    /// The surface the backdrop belongs to.
    pub fn owner(&self) -> &Id {
        &self.owner
    }

    /// The disjoint rectangles the backdrop covers (output coordinates of the list).
    pub fn shape(&self) -> &[Rectangle<i32, Physical>] {
        &self.shape
    }

    /// The parameters it was asked for.
    pub fn params(&self) -> &BlurParams {
        &self.params
    }

    /// The look of the composite.
    pub fn look(&self) -> BlurLook {
        self.look
    }

    /// The plan of its chain.
    pub fn plan(&self) -> BlurPlan {
        self.plan
    }

    /// Whether it blurs only what is below the windows (`xray`).
    pub fn xray(&self) -> bool {
        self.params.xray
    }

    /// What it shares with the context.
    pub(super) fn state(&self) -> &Rc<RefCell<BackdropState>> {
        &self.state
    }

    /// Whether the picture is ready to draw.
    pub fn is_ready(&self) -> bool {
        self.state.borrow().is_ready()
    }
}

/// The composite's look from the resolved parameters.
pub fn look_of(params: &BlurParams) -> BlurLook {
    BlurLook {
        noise: params.noise,
        brightness: params.brightness,
        contrast: params.contrast,
        vibrancy: params.vibrancy,
        vibrancy_darkness: params.vibrancy_darkness,
    }
}

impl Element for BackdropElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.state.borrow().commit()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        // `B` is half the size of `S`. Where in `B` the geometry is depends on where the region
        // `S` holds begins, which moves with the picture; the tracker compares `src` between frames
        // and redraws a whole element whose `src` changed (and so do the trackers that probe the
        // list for another backdrop), so `src` is only the size and `draw` places the picture itself.
        Rectangle::from_size(
            (
                f64::from(self.geometry.size.w) / 2.0,
                f64::from(self.geometry.size.h) / 2.0,
            )
                .into(),
        )
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.geometry
    }

    fn damage_since(&self, _scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        let geometry = self.geometry;
        match self.state.borrow().damage_since(commit) {
            // The history does not reach back that far: everything.
            None => DamageSet::from_slice(&[Rectangle::from_size(geometry.size)]),
            Some(damage) => damage
                .into_iter()
                .filter_map(|rect| rect.intersection(geometry))
                .map(|rect| Rectangle::new(rect.loc - geometry.loc, rect.size))
                .collect(),
        }
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        // What shows of the backdrop is opaque when it is not faded and there is a picture:
        // the tracker then draws what is beneath only outside it (the rounded corners are cut
        // out by the wrapper's clip).
        if self.alpha < 1.0 || !self.is_ready() {
            return OpaqueRegions::default();
        }
        let geometry = self.geometry;
        self.shape
            .iter()
            .map(|rect| Rectangle::new(rect.loc - geometry.loc, rect.size))
            .collect()
    }

    fn alpha(&self) -> f32 {
        self.alpha
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<VulkanRenderer> for BackdropElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        let state = self.state.borrow();
        let Some(texture) = state.texture.as_ref() else {
            return Ok(());
        };
        // `src` says how big the picture is next to `dst` (half); its place in `B` is where the
        // region `S` holds begins.
        let (fx, fy) = (
            src.size.w / f64::from(dst.size.w.max(1)),
            src.size.h / f64::from(dst.size.h.max(1)),
        );
        let origin = state.origin;
        let mut first = true;
        for rect in &self.shape {
            let relative = Rectangle::new(rect.loc - self.geometry.loc, rect.size);
            // The damage handed in is relative to `dst`; the draw wants it relative to the part.
            let pieces: Vec<Rectangle<i32, Physical>> = damage
                .iter()
                .filter_map(|piece| piece.intersection(relative))
                .map(|piece| Rectangle::new(piece.loc - relative.loc, piece.size))
                .collect();
            if pieces.is_empty() {
                continue;
            }
            // A draw takes the source colour and the clip the wrapper set; later parts need them again.
            if !first {
                frame.set_source_color(self.working);
            }
            first = false;
            let part_dst = Rectangle::new(dst.loc + relative.loc, relative.size);
            let offset = rect.loc - origin;
            let part_src = Rectangle::new(
                (f64::from(offset.x) * fx, f64::from(offset.y) * fy).into(),
                (f64::from(relative.size.w) * fx, f64::from(relative.size.h) * fy).into(),
            );
            frame.draw_backdrop(texture, part_src, part_dst, &pieces, &self.look, self.alpha)?;
        }
        Ok(())
    }

    fn underlying_storage(&self, _renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        // Always composited: the picture is a texture of the compositor's own making.
        None
    }
}

#[cfg(test)]
mod tests {
    use smithay::utils::Transform;

    use super::*;
    use crate::effects::config::BlurConfig;
    use crate::effects::rules::BlurOverrides;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn element(shape: Vec<Rectangle<i32, Physical>>, alpha: f32) -> BackdropElement {
        let params = BlurOverrides::default().over(&BlurConfig::default());
        let request = BackdropRequest {
            owner: Id::new(),
            shape,
            params,
            alpha,
        };
        let plan = BlurPlan::new(params.size, params.passes, 1.0);
        BackdropElement::new(
            Id::new(),
            request,
            plan,
            ImageDescription::SDR_SRGB,
            Rc::new(RefCell::new(BackdropState::default())),
        )
    }

    const SCALE: Scale<f64> = Scale { x: 1.0, y: 1.0 };

    #[test]
    fn a_fresh_element_is_damaged_whole_and_an_old_commit_falls_back_to_the_whole_geometry() {
        let e = element(vec![rect(10, 20, 100, 50)], 1.0);
        // The first tracker asks with no commit: everything, relative to the geometry.
        assert_eq!(
            e.damage_since(SCALE, None).into_iter().collect::<Vec<_>>(),
            [rect(0, 0, 100, 50)]
        );
        let first = e.current_commit();
        // No damage since: nothing.
        assert!(e.damage_since(SCALE, Some(first)).is_empty());
        // Damage in output coordinates comes back relative and clipped to the geometry.
        e.state()
            .borrow_mut()
            .add_damage([rect(0, 0, 40, 40), rect(50, 30, 10, 10)]);
        let since: Vec<_> = e.damage_since(SCALE, Some(first)).into_iter().collect();
        assert_eq!(since, [rect(0, 0, 30, 20), rect(40, 10, 10, 10)]);
        // A commit the bag no longer holds: the whole geometry.
        for _ in 0..DAMAGE_DEPTH + 1 {
            e.state().borrow_mut().add_damage([rect(10, 20, 1, 1)]);
        }
        assert_eq!(
            e.damage_since(SCALE, Some(first)).into_iter().collect::<Vec<_>>(),
            [rect(0, 0, 100, 50)]
        );
        // Empty damage moves nothing.
        let now = e.current_commit();
        e.state().borrow_mut().add_damage([rect(0, 0, 0, 0)]);
        assert_eq!(e.current_commit(), now);
    }

    #[test]
    fn opaque_regions_need_a_picture_and_no_fade() {
        let shape = vec![rect(10, 20, 100, 50), rect(200, 20, 30, 50)];
        let e = element(shape.clone(), 1.0);
        assert!(
            e.opaque_regions(SCALE).is_empty(),
            "no picture yet: what is beneath shows"
        );
        e.state().borrow_mut().publish(None, (0, 0).into());
        let regions: Vec<_> = e.opaque_regions(SCALE).into_iter().collect();
        assert_eq!(regions, [rect(0, 0, 100, 50), rect(190, 0, 30, 50)]);
        let faded = element(shape, 0.5);
        faded.state().borrow_mut().publish(None, (0, 0).into());
        assert!(
            faded.opaque_regions(SCALE).is_empty(),
            "a fading backdrop is not opaque"
        );
    }

    #[test]
    fn the_source_is_half_the_geometry_whatever_the_picture() {
        let e = element(vec![rect(110, 70, 100, 50)], 1.0);
        let src = e.src();
        assert_eq!((src.loc.x, src.loc.y, src.size.w, src.size.h), (0.0, 0.0, 50.0, 25.0));
        // Publishing a picture for a region elsewhere leaves it alone: a tracker compares `src` between frames.
        e.state().borrow_mut().publish(None, (100, 60).into());
        assert_eq!(e.src(), src);
        assert_eq!(e.geometry(SCALE), rect(110, 70, 100, 50));
        assert_eq!(e.transform(), Transform::Normal);
        assert_eq!(e.kind(), Kind::Unspecified);
    }
}
