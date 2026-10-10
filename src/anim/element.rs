//! The render element of an animated draw: another element drawn through a [`Xf`].
//!
//! The wrapper keeps the wrapped element's [`Id`], so the damage tracker treats it as the same
//! element before, during and after the animation: it damages where the element was and where it is
//! now when the geometry moves, and the wrapper's own commit counter, which changes on every
//! frame it is built for, makes it redraw whole (the opacity is not part of what the tracker
//! compares, so a fade needs it). It declares no opaque regions and no storage: an animated element
//! is always composited, never put on a plane, which is how an animation turns direct scanout
//! off for exactly as long as it touches the window.

use std::rc::Rc;

use smithay::{
    backend::renderer::{
        element::{Element, Id, Kind, RenderElement, UnderlyingStorage},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    utils::{Buffer as BufferCoords, Physical, Rectangle, Scale, Transform},
};

use crate::{
    backend::render_elements::SkarnRenderElement,
    render::{VulkanError, VulkanFrame, VulkanRenderer, Xf},
};

/// The commit counters of animated frames start here, far above those of surfaces and
/// decorations (which count their own commits from 0), so the first frame after an animation
/// can never look unchanged against the last one inside it.
const COMMIT_BASE: usize = 1 << 40;

/// `inner` drawn through `xf`.
#[derive(Debug)]
pub struct AnimatedElement {
    inner: Rc<SkarnRenderElement>,
    xf: Xf,
    commit: usize,
}

impl AnimatedElement {
    /// `inner` through `xf`, for the frame numbered `frame`.
    pub fn new(inner: Rc<SkarnRenderElement>, xf: Xf, frame: usize) -> AnimatedElement {
        AnimatedElement {
            inner,
            xf,
            commit: COMMIT_BASE.wrapping_add(frame),
        }
    }
}

impl Element for AnimatedElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::from(self.commit)
    }

    fn location(&self, scale: Scale<f64>) -> smithay::utils::Point<i32, Physical> {
        self.geometry(scale).loc
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        self.inner.src()
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.xf.map_rect(self.inner.geometry(scale))
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        // Every frame of an animation is drawn whole: the opacity and the scale change all of it.
        if commit == Some(self.current_commit()) {
            return DamageSet::default();
        }
        DamageSet::from_slice(&[Rectangle::from_size(self.geometry(scale).size)])
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha() * self.xf.alpha
    }

    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl RenderElement<VulkanRenderer> for AnimatedElement {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, BufferCoords>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        frame.set_xf(Some(self.xf));
        let result = self.inner.draw(frame, src, dst, damage, &[], cache);
        frame.set_xf(None);
        result
    }

    fn underlying_storage(&self, _renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}
