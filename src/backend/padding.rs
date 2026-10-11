//! Keeping the damage tracker from redrawing what did not change: padded groups of elements.
//!
//! Smithay's `OutputDamageTracker` (the one inside the DRM compositor and the headless sink) keeps
//! for every element the place it was drawn at and its *z-index*, the element's position among
//! the visible ones of the front-to-back list (`renderer/damage/mod.rs`, `instance_matches` and the
//! loop after "if the element has been moved or it's alpha or z index changed, damage it"). An
//! element whose z-index differs from last frame's is damaged completely. So whenever a visible
//! element appears or goes in front of others (a tooltip, a popup, a toast, a button's hover
//! highlight in a titlebar, a window's own decoration), every element behind it is redrawn whole,
//! however far away it is: a tooltip over the bar redrew half the screen behind it (measured:
//! `docs/ARCHITECTURE.md`, "Damage and frame accounting").
//!
//! The elements that come and go are damaged as they should be (an element that appears damages
//! its own geometry, one that goes damages where it was), and every element behind them is redrawn
//! wherever the damage reaches it, so the z-index check adds nothing but this cost. It cannot be
//! switched off, so it is kept from firing: the list is made up of *groups* (the pointer's
//! overlays, the panel's popup band and the layers around it, the bar, each window with its
//! decoration), and each group is padded with elements that draw nothing to a size that only
//! grows, so a group that gains or loses a visible element leaves the position of everything
//! behind it as it was.
//!
//! Visibility is what the tracker counts (an element completely behind opaque regions is
//! skipped), so the padding works it out the way the tracker does, front to back with the
//! opaque regions of what came before, and a pad is only counted if it is itself visible: it is
//! a pixel put where nothing opaque is in front of it. A group that is hidden altogether still
//! contributes its pads, which is what it contributed while it showed.
//!
//! Not padded: the pointer (the compositor takes it out of the tracker's list when it goes on the
//! cursor plane, so it must not be counted here either), and a fullscreen or locked output's
//! list, whose whole point is that nothing else is in it (direct scanout needs the window to be
//! the only element).

use std::{collections::HashMap, ops::Range};

use smithay::{
    backend::renderer::{
        element::{Element, Id, RenderElement},
        utils::CommitCounter,
    },
    desktop::Window,
    utils::{Buffer as BufferCoords, Physical, Point, Rectangle, Scale, Size},
};

use super::render_elements::SkarnRenderElement;
use crate::render::{VulkanError, VulkanFrame, VulkanRenderer};

/// An element that draws nothing: one pixel, at a place chosen to be visible, so the damage
/// tracker counts it (see the module documentation).
#[derive(Debug)]
pub struct PadElement {
    id: Id,
    at: Point<i32, Physical>,
}

impl Element for PadElement {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        CommitCounter::default()
    }

    fn src(&self) -> Rectangle<f64, BufferCoords> {
        Rectangle::from_size((1.0, 1.0).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::new(self.at, (1, 1).into())
    }
}

impl RenderElement<VulkanRenderer> for PadElement {
    fn draw(
        &self,
        _frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, BufferCoords>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        Ok(())
    }
}

/// What a group of the list is.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// The drag icon and Skarn's overlays, behind the pointer.
    Overlays,
    /// The panel's popup band, the overlay layer, the toast band and the top layer.
    Front,
    /// The panel's bar band.
    Bar,
    /// A window: its surfaces and popups, then its decoration.
    Window(Window),
}

impl Slot {
    /// How many visible elements the group is padded to at least.
    fn least(&self) -> usize {
        match self {
            Slot::Overlays => 8,
            Slot::Front | Slot::Bar | Slot::Window(_) => 16,
        }
    }
}

/// Where a group is in the list.
#[derive(Clone, Debug)]
pub struct Mark {
    pub slot: Slot,
    pub range: Range<usize>,
}

/// How the sizes of an output's groups were, and the ids of the pads in each.
#[derive(Debug, Default)]
pub struct Padding {
    sizes: HashMap<Slot, usize>,
    ids: HashMap<Slot, Vec<Id>>,
}

/// `SKARN_DISABLE_PADDING=1`: no padding, for comparing what it saves or ruling it out.
fn disabled() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("SKARN_DISABLE_PADDING")
            .map(|value| !matches!(value.trim(), "" | "0" | "false" | "no"))
            .unwrap_or(false)
    })
}

/// Rounds `n` up to a multiple of 8.
fn round_up(n: usize) -> usize {
    n.div_ceil(8) * 8
}

/// Whether `rect` contains `point`.
fn contains(rect: &Rectangle<i32, Physical>, point: Point<i32, Physical>) -> bool {
    point.x >= rect.loc.x
        && point.y >= rect.loc.y
        && point.x < rect.loc.x + rect.size.w
        && point.y < rect.loc.y + rect.size.h
}

impl Padding {
    /// Forgets the sizes (the output's mode or scale changed: everything is drawn afresh anyway).
    pub fn reset(&mut self) {
        self.sizes.clear();
        self.ids.clear();
    }

    /// The sizes the groups have grown to, in elements (for the tests and the log).
    #[cfg(test)]
    pub fn size_of(&self, slot: &Slot) -> Option<usize> {
        self.sizes.get(slot).copied()
    }

    /// `elements` with every group in `marks` padded to its size, for an output of `size` drawn at
    /// `scale`. `marks` are in list order and do not overlap.
    pub fn apply(
        &mut self,
        elements: Vec<SkarnRenderElement>,
        marks: &[Mark],
        scale: Scale<f64>,
        size: Size<i32, Physical>,
    ) -> Vec<SkarnRenderElement> {
        if marks.is_empty() || disabled() {
            return elements;
        }
        let output = Rectangle::from_size(size);
        // What the tracker sees before each element: the opaque regions of the visible ones in
        // front of it.
        let mut opaque: Vec<Rectangle<i32, Physical>> = Vec::new();
        let mut scratch: Vec<Rectangle<i32, Physical>> = Vec::new();
        let mut padded = Vec::with_capacity(elements.len() + 64);
        let mut elements = elements.into_iter();
        let mut next = 0;
        for mark in marks {
            // What comes before the group, outside any (the pointer): in front of it, not in it.
            for element in elements.by_ref().take(mark.range.start.saturating_sub(next)) {
                visible(&element, scale, output, &mut opaque, &mut scratch);
                padded.push(element);
            }
            let mut counted = 0;
            for element in elements.by_ref().take(mark.range.len()) {
                if visible(&element, scale, output, &mut opaque, &mut scratch) {
                    counted += 1;
                }
                padded.push(element);
            }
            self.pad(mark, counted, &opaque, output, &mut padded);
            next = mark.range.end;
        }
        padded.extend(elements);
        // A window that is gone leaves nothing behind.
        let seen: Vec<&Slot> = marks.iter().map(|mark| &mark.slot).collect();
        self.sizes
            .retain(|slot, _| !matches!(slot, Slot::Window(_)) || seen.contains(&slot));
        self.ids
            .retain(|slot, _| !matches!(slot, Slot::Window(_)) || seen.contains(&slot));
        padded
    }

    /// Appends the pads of the group `mark` to `padded`, which ends with the group's last element.
    fn pad(
        &mut self,
        mark: &Mark,
        visible: usize,
        opaque: &[Rectangle<i32, Physical>],
        output: Rectangle<i32, Physical>,
        padded: &mut Vec<SkarnRenderElement>,
    ) {
        let size = self.sizes.entry(mark.slot.clone()).or_insert_with(|| mark.slot.least());
        if visible > *size {
            // Room to grow into: the size never shrinks, and growing moves everything behind.
            *size = round_up(visible + visible / 4);
        }
        let wanted = *size - visible;
        if wanted == 0 {
            return;
        }
        let Some(at) = free_pixel(output, opaque) else {
            // Nothing is visible from here on: what is behind is hidden whatever the group does.
            return;
        };
        let ids = self.ids.entry(mark.slot.clone()).or_default();
        while ids.len() < wanted {
            ids.push(Id::new());
        }
        for id in ids.iter().take(wanted) {
            padded.push(SkarnRenderElement::Pad(PadElement { id: id.clone(), at }));
        }
    }
}

/// Whether the tracker counts `element`: it is on the output and not completely behind the opaque
/// regions of the elements counted before it, which `opaque` holds; if it counts, its own opaque
/// regions join them.
fn visible(
    element: &SkarnRenderElement,
    scale: Scale<f64>,
    output: Rectangle<i32, Physical>,
    opaque: &mut Vec<Rectangle<i32, Physical>>,
    scratch: &mut Vec<Rectangle<i32, Physical>>,
) -> bool {
    let geometry = element.geometry(scale);
    let Some(on_output) = geometry.intersection(output) else {
        return false;
    };
    scratch.clear();
    scratch.push(on_output);
    *scratch = Rectangle::subtract_rects_many_in_place(std::mem::take(scratch), opaque.iter().copied());
    if scratch.iter().all(|rect| rect.is_empty()) {
        return false;
    }
    opaque.extend(element.opaque_regions(scale).into_iter().filter_map(|mut region| {
        region.loc += geometry.loc;
        region.intersection(output)
    }));
    true
}

/// A pixel of `output` that none of `opaque` covers, if one of the few places tried is free: the
/// corners and the middle, where a pad does no harm.
fn free_pixel(output: Rectangle<i32, Physical>, opaque: &[Rectangle<i32, Physical>]) -> Option<Point<i32, Physical>> {
    let (w, h) = (output.size.w, output.size.h);
    let candidates = [
        (0, 0),
        (w - 1, 0),
        (0, h - 1),
        (w - 1, h - 1),
        (w / 2, 0),
        (w / 2, h - 1),
        (0, h / 2),
        (w - 1, h / 2),
        (w / 2, h / 2),
    ];
    candidates
        .into_iter()
        .map(|(x, y)| Point::from((x, y)))
        .find(|point| output.size.w > 0 && output.size.h > 0 && !opaque.iter().any(|rect| contains(rect, *point)))
}

#[cfg(test)]
mod tests {
    use smithay::{
        backend::renderer::{element::Kind, Color32F},
        utils::{Physical, Rectangle},
    };
    use smithay::backend::renderer::element::solid::SolidColorRenderElement;

    use super::*;
    use crate::{backend::render_elements::ColorManaged, color::OutputColorState};

    const SCALE: Scale<f64> = Scale { x: 1.0, y: 1.0 };

    fn solid(id: &Id, x: i32, y: i32, w: i32, h: i32, opaque: bool) -> SkarnRenderElement {
        let colour = if opaque { Color32F::new(1.0, 1.0, 1.0, 1.0) } else { Color32F::new(1.0, 1.0, 1.0, 0.5) };
        let element = SolidColorRenderElement::new(
            id.clone(),
            Rectangle::<i32, Physical>::new((x, y).into(), (w, h).into()),
            CommitCounter::default(),
            colour,
            Kind::Unspecified,
        );
        SkarnRenderElement::Solid(ColorManaged::passthrough(element, &OutputColorState::SDR))
    }

    fn pads(list: &[SkarnRenderElement]) -> usize {
        list.iter().filter(|element| matches!(element, SkarnRenderElement::Pad(_))).count()
    }

    /// The position of each element of `list` among the visible ones, as the tracker counts it.
    fn z_indices(list: &[SkarnRenderElement], size: Size<i32, Physical>) -> HashMap<Id, usize> {
        let output = Rectangle::from_size(size);
        let mut opaque = Vec::new();
        let mut scratch = Vec::new();
        let mut z = HashMap::new();
        let mut count = 0;
        for element in list {
            if visible(element, SCALE, output, &mut opaque, &mut scratch) {
                z.insert(element.id().clone(), count);
                count += 1;
            }
        }
        z
    }

    #[test]
    fn a_group_that_grows_leaves_what_is_behind_it_where_it_was() {
        let size: Size<i32, Physical> = (1000, 800).into();
        let back = Id::new();
        let front: Vec<Id> = (0..6).map(|_| Id::new()).collect();
        let mut padding = Padding::default();
        let build = |padding: &mut Padding, n: usize| {
            let mut list: Vec<SkarnRenderElement> =
                front.iter().take(n).enumerate().map(|(i, id)| solid(id, 10 + 20 * i as i32, 10, 15, 15, true)).collect();
            list.push(solid(&back, 0, 0, 1000, 800, true));
            let marks = [Mark { slot: Slot::Front, range: 0..n }];
            padding.apply(list, &marks, SCALE, size)
        };
        // Without padding the element behind moves with every element that appears in front.
        let with_two = build(&mut padding, 2);
        let with_five = build(&mut padding, 5);
        assert_eq!(z_indices(&with_two, size)[&back], z_indices(&with_five, size)[&back]);
        assert_eq!(pads(&with_two), Slot::Front.least() - 2);
        assert_eq!(pads(&with_five), Slot::Front.least() - 5);
    }

    #[test]
    fn a_group_grows_by_rounding_up_and_never_shrinks() {
        let size: Size<i32, Physical> = (1000, 800).into();
        let ids: Vec<Id> = (0..40).map(|_| Id::new()).collect();
        let mut padding = Padding::default();
        let list = |n: usize| -> (Vec<SkarnRenderElement>, [Mark; 1]) {
            let elements = ids.iter().take(n).enumerate().map(|(i, id)| solid(id, 3 * i as i32, 0, 2, 2, false)).collect();
            (elements, [Mark { slot: Slot::Bar, range: 0..n }])
        };
        let (elements, marks) = list(30);
        let out = padding.apply(elements, &marks, SCALE, size);
        // 30 visible: room for a quarter more, in a multiple of 8.
        assert_eq!(padding.size_of(&Slot::Bar), Some(40));
        assert_eq!(pads(&out), 10);
        let (elements, marks) = list(3);
        let out = padding.apply(elements, &marks, SCALE, size);
        assert_eq!(padding.size_of(&Slot::Bar), Some(40), "the size never shrinks");
        assert_eq!(pads(&out), 37);
    }

    #[test]
    fn a_list_without_groups_is_left_alone() {
        let size: Size<i32, Physical> = (1000, 800).into();
        let id = Id::new();
        let out = Padding::default().apply(vec![solid(&id, 0, 0, 10, 10, true)], &[], SCALE, size);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn pads_are_where_nothing_covers_them() {
        let size: Size<i32, Physical> = (1000, 800).into();
        let (cover, behind) = (Id::new(), Id::new());
        let mut padding = Padding::default();
        // A cover over the whole output: nothing behind it is visible, and no pixel is free.
        let list = vec![solid(&cover, 0, 0, 1000, 800, true), solid(&behind, 100, 100, 50, 50, true)];
        let marks = [
            Mark { slot: Slot::Front, range: 0..1 },
            Mark { slot: Slot::Bar, range: 1..2 },
        ];
        let out = padding.apply(list, &marks, SCALE, size);
        assert_eq!(pads(&out), 0);
        // A cover over the left half: the pads of what follows sit in a corner on the right.
        let list = vec![solid(&cover, 0, 0, 500, 800, true), solid(&behind, 100, 100, 50, 50, true)];
        let out = padding.apply(list, &marks, SCALE, size);
        let bar_pads: Vec<&PadElement> = out
            .iter()
            .filter_map(|element| match element {
                SkarnRenderElement::Pad(pad) => Some(pad),
                _ => None,
            })
            .collect();
        assert!(!bar_pads.is_empty());
        assert!(bar_pads.iter().all(|pad| pad.at.x >= 500), "a pad is under the cover");
        // An empty group pads to its size.
        let list = vec![solid(&behind, 100, 100, 50, 50, true)];
        let marks = [Mark { slot: Slot::Overlays, range: 0..0 }];
        let out = padding.apply(list, &marks, SCALE, size);
        assert_eq!(pads(&out), Slot::Overlays.least());
        assert!(matches!(out.last(), Some(SkarnRenderElement::Solid(_))), "the pads come before what follows");
    }
}
