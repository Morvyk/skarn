//! Damage tracking for captures: which frames have new content, what a frame reports as
//! damage, and what has to be redrawn in a client buffer that holds an older frame.
//!
//! Every session draws through a [`ScenePipeline`] of two Smithay damage trackers:
//!
//! * the **probe** only computes damage (no GPU). Asked with age 1 for every pending frame, it
//!   answers what changed since the last frame the session delivered, or nothing: Smithay
//!   returns early without touching its state when nothing changed, so a probe that found
//!   nothing leaves it comparing against the delivered frame. No damage means no new content,
//!   and the frame waits. What it finds is exactly the damage the frame reports.
//! * the **painter** draws, always with age 1: it redraws what changed since *its* last frame,
//!   as if the target held that frame. A client cycles through several buffers, though, and
//!   each holds whichever frame it was last filled with. [`DamageHistory`] remembers the damage
//!   of the last delivered frames and which frame each buffer holds, and a [`DamageInjector`]
//!   (an invisible element in front of the scene) reports what the buffer missed as fresh
//!   damage, so the painter redraws that too. The client's own `damage_buffer` rectangles go
//!   the same way. The result is exact whatever the rotation of buffers.
//!
//! The probe and the painter see the same elements and move from delivered frame to delivered
//! frame together. Whatever goes wrong after a probe found damage (a buffer the driver cannot
//! bind, a failed render or readback) replaces the pipeline, so the next frame is drawn and
//! reported whole: a probe must never have taken damage the client did not get.
//!
//! An output's scene may hold the backdrops of blurred windows ([`PaintElement::Scene`] elements like
//! any other, [`crate::effects::context::BlurContext`] keeps their pictures). The pipeline does
//! not know them: the capture hook tracks the scene before the probe, so a change behind a
//! backdrop is damage like any, and runs the context's jobs after the probe found something and
//! before the painter draws ([`super::render`]).
//!
//! Captures are upright (`Transform::Normal`) with their origin at the buffer's top-left
//! corner, so the physical coordinates the trackers work in are the buffer coordinates the
//! protocol reports damage in.

use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
};

use smithay::{
    backend::renderer::{
        damage::{Error as DamageError, OutputDamageTracker},
        element::{texture::TextureRenderElement, Element, Id, Kind, RenderElement, UnderlyingStorage},
        sync::SyncPoint,
        utils::{CommitCounter, DamageSet, OpaqueRegions},
        Color32F,
    },
    reexports::wayland_server::backend::ObjectId,
    utils::{Buffer, Physical, Point, Rectangle, Scale, Size, Transform},
};

use crate::{
    backend::render_elements::SkarnRenderElement,
    effects::track::Beneath,
    render::{VulkanError, VulkanFrame, VulkanRenderer, VulkanTarget, VulkanTexture},
};

/// How many delivered frames [`DamageHistory`] remembers. A buffer that missed more than that
/// is redrawn whole; a client rotating through more buffers than this gains nothing anyway.
const HISTORY_FRAMES: usize = 16;

/// The damage of the last delivered frames, and which of them each client buffer holds.
///
/// Frames are numbered in the order they were delivered (drawn into a buffer). The damage of
/// frame `n` is what changed between frames `n - 1` and `n`, so a buffer that holds frame `k`
/// is brought up to date by redrawing the damage of every frame after `k`. Keyed by the
/// `wl_buffer`'s object id; tests use plain numbers.
#[derive(Debug)]
pub(crate) struct DamageHistory<K = ObjectId> {
    /// The buffer size: what "the whole buffer" is.
    size: Size<i32, Physical>,
    /// The number the next delivered frame gets.
    next: u64,
    /// The damage of the last [`HISTORY_FRAMES`] frames, oldest first; the last entry is
    /// frame `next - 1`.
    frames: VecDeque<Vec<Rectangle<i32, Physical>>>,
    /// Which frame each buffer holds. Buffers holding a frame too old to be brought up to date
    /// are forgotten, which keeps this at most one entry per remembered frame.
    fills: HashMap<K, u64>,
}

impl<K: Eq + Hash> DamageHistory<K> {
    /// An empty history for buffers of `size`: every buffer is redrawn whole.
    pub fn new(size: Size<i32, Physical>) -> Self {
        DamageHistory {
            size,
            next: 0,
            frames: VecDeque::with_capacity(HISTORY_FRAMES),
            fills: HashMap::new(),
        }
    }

    /// What has to be redrawn in `buffer` for the next frame: `new` (what changed since the
    /// last delivered frame), the `client`'s damage, and the damage of every frame the buffer
    /// missed; the whole buffer when the buffer holds no frame the history can bring up to
    /// date (unknown, or older than the history). Clipped to the buffer.
    pub fn stale(
        &self,
        buffer: &K,
        client: &[Rectangle<i32, Physical>],
        new: &[Rectangle<i32, Physical>],
    ) -> Vec<Rectangle<i32, Physical>> {
        let whole = Rectangle::from_size(self.size);
        let oldest = self.next - self.frames.len() as u64;
        let Some(filled) = self.fills.get(buffer).copied().filter(|filled| filled + 1 >= oldest) else {
            return vec![whole];
        };
        // Frames `filled + 1 ..= next - 1` went into other buffers.
        let missed = self.frames.iter().skip((filled + 1 - oldest) as usize).flatten();
        missed
            .chain(client)
            .chain(new)
            .filter_map(|rect| rect.intersection(whole))
            .filter(|rect| !rect.is_empty())
            .collect()
    }

    /// A frame whose damage was `new` was drawn into `buffer`.
    pub fn record(&mut self, buffer: K, new: Vec<Rectangle<i32, Physical>>) {
        self.frames.push_back(new);
        if self.frames.len() > HISTORY_FRAMES {
            self.frames.pop_front();
        }
        self.fills.insert(buffer, self.next);
        self.next += 1;
        let oldest = self.next - self.frames.len() as u64;
        self.fills.retain(|_, filled| *filled + 1 >= oldest);
    }
}

/// An invisible element covering the whole buffer that reports [`DamageInjector::inject`]ed
/// rectangles as fresh damage, so the damage tracker drawing the scene redraws them. It is never
/// drawn and never opaque; placed first in the element list, its presence alone adds no damage.
#[derive(Debug)]
pub(crate) struct DamageInjector {
    id: Id,
    commit: CommitCounter,
    size: Size<i32, Physical>,
    rects: Vec<Rectangle<i32, Physical>>,
}

impl DamageInjector {
    /// An injector for buffers of `size`, reporting nothing yet.
    pub fn new(size: Size<i32, Physical>) -> Self {
        DamageInjector {
            id: Id::new(),
            commit: CommitCounter::default(),
            size,
            rects: Vec::new(),
        }
    }

    /// Reports `rects` as damage to the next render.
    pub fn inject(&mut self, rects: Vec<Rectangle<i32, Physical>>) {
        // A new commit is what makes the tracker ask for the damage; without rectangles the
        // last commit stays, and the tracker sees nothing.
        if !rects.is_empty() {
            self.commit.increment();
        }
        self.rects = rects;
    }
}

impl Element for DamageInjector {
    fn id(&self) -> &Id {
        &self.id
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        Rectangle::from_size((f64::from(self.size.w), f64::from(self.size.h)).into())
    }

    fn geometry(&self, _scale: Scale<f64>) -> Rectangle<i32, Physical> {
        Rectangle::from_size(self.size)
    }

    fn damage_since(&self, _scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        if commit == Some(self.commit) {
            DamageSet::default()
        } else {
            DamageSet::from_slice(&self.rects)
        }
    }
}

impl RenderElement<VulkanRenderer> for DamageInjector {
    fn draw(
        &self,
        _frame: &mut VulkanFrame<'_, '_>,
        _src: Rectangle<f64, Buffer>,
        _dst: Rectangle<i32, Physical>,
        _damage: &[Rectangle<i32, Physical>],
        _opaque_regions: &[Rectangle<i32, Physical>],
        _cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        Ok(())
    }
}

/// What the trackers see: the painter's injector, then the elements of a scene, borrowed so that
/// one scene serves every session of a source (and an output's mirror).
#[derive(Clone, Copy, Debug)]
pub(crate) enum PaintElement<'a> {
    Injector(&'a DamageInjector),
    Scene(&'a SkarnRenderElement),
    /// A view drawn as a texture: an output's mirror in the all-outputs source.
    Texture(&'a TextureRenderElement<VulkanTexture>),
    /// An element of the display's list seen from a blurred backdrop's region
    /// ([`crate::effects::track::Beneath`]): the scene beneath the backdrop, drawn into `S`.
    Beneath(Beneath<'a>),
}

impl Element for PaintElement<'_> {
    fn id(&self) -> &Id {
        match self {
            PaintElement::Injector(e) => e.id(),
            PaintElement::Scene(e) => e.id(),
            PaintElement::Texture(e) => e.id(),
            PaintElement::Beneath(e) => e.id(),
        }
    }

    fn current_commit(&self) -> CommitCounter {
        match self {
            PaintElement::Injector(e) => e.current_commit(),
            PaintElement::Scene(e) => e.current_commit(),
            PaintElement::Texture(e) => e.current_commit(),
            PaintElement::Beneath(e) => e.current_commit(),
        }
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        match self {
            PaintElement::Injector(e) => e.location(scale),
            PaintElement::Scene(e) => e.location(scale),
            PaintElement::Texture(e) => e.location(scale),
            PaintElement::Beneath(e) => e.location(scale),
        }
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        match self {
            PaintElement::Injector(e) => e.src(),
            PaintElement::Scene(e) => e.src(),
            // The texture element has an inherent `src` (in its own logical space) as well.
            PaintElement::Texture(e) => Element::src(*e),
            PaintElement::Beneath(e) => e.src(),
        }
    }

    fn transform(&self) -> Transform {
        match self {
            PaintElement::Injector(e) => e.transform(),
            PaintElement::Scene(e) => e.transform(),
            PaintElement::Texture(e) => e.transform(),
            PaintElement::Beneath(e) => e.transform(),
        }
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        match self {
            PaintElement::Injector(e) => e.geometry(scale),
            PaintElement::Scene(e) => e.geometry(scale),
            PaintElement::Texture(e) => e.geometry(scale),
            PaintElement::Beneath(e) => e.geometry(scale),
        }
    }

    fn damage_since(&self, scale: Scale<f64>, commit: Option<CommitCounter>) -> DamageSet<i32, Physical> {
        match self {
            PaintElement::Injector(e) => e.damage_since(scale, commit),
            PaintElement::Scene(e) => e.damage_since(scale, commit),
            PaintElement::Texture(e) => Element::damage_since(*e, scale, commit),
            PaintElement::Beneath(e) => e.damage_since(scale, commit),
        }
    }

    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        match self {
            PaintElement::Injector(e) => e.opaque_regions(scale),
            PaintElement::Scene(e) => e.opaque_regions(scale),
            PaintElement::Texture(e) => e.opaque_regions(scale),
            PaintElement::Beneath(e) => e.opaque_regions(scale),
        }
    }

    fn alpha(&self) -> f32 {
        match self {
            PaintElement::Injector(e) => e.alpha(),
            PaintElement::Scene(e) => e.alpha(),
            PaintElement::Texture(e) => e.alpha(),
            PaintElement::Beneath(e) => e.alpha(),
        }
    }

    fn kind(&self) -> Kind {
        match self {
            PaintElement::Injector(e) => e.kind(),
            PaintElement::Scene(e) => e.kind(),
            PaintElement::Texture(e) => e.kind(),
            PaintElement::Beneath(e) => e.kind(),
        }
    }
}

impl RenderElement<VulkanRenderer> for PaintElement<'_> {
    fn draw(
        &self,
        frame: &mut VulkanFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), VulkanError> {
        match self {
            PaintElement::Injector(e) => e.draw(frame, src, dst, damage, opaque_regions, cache),
            PaintElement::Scene(e) => e.draw(frame, src, dst, damage, opaque_regions, cache),
            // Untagged: the frame's source is sRGB SDR, which a view drawn in SDR holds.
            PaintElement::Texture(e) => {
                RenderElement::<VulkanRenderer>::draw(*e, frame, src, dst, damage, opaque_regions, cache)
            }
            PaintElement::Beneath(e) => e.draw(frame, src, dst, damage, opaque_regions, cache),
        }
    }

    // Captures are drawn, never scanned out.
    fn underlying_storage(&self, _renderer: &mut VulkanRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// The damage tracking of one session: probe, painter, injector and buffer history, for buffers
/// of one size drawn at one scale (a new pipeline when either changes).
#[derive(Debug)]
pub(crate) struct ScenePipeline {
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    /// Finds new content without drawing.
    probe: OutputDamageTracker,
    /// Draws.
    painter: OutputDamageTracker,
    injector: DamageInjector,
    /// Which frame each client buffer holds.
    pub history: DamageHistory,
    /// The clear colour the probe last saw. The probe never draws, so its tracker is never told
    /// the clear colour; a change (a window going fullscreen) is caught here.
    probe_clear: Option<Color32F>,
}

impl ScenePipeline {
    /// A pipeline for buffers of `size` showing elements built at `scale`. Its first probe
    /// finds everything new.
    pub fn new(size: Size<i32, Physical>, scale: Scale<f64>) -> Self {
        ScenePipeline {
            size,
            scale,
            probe: OutputDamageTracker::new(size, scale, Transform::Normal),
            painter: OutputDamageTracker::new(size, scale, Transform::Normal),
            injector: DamageInjector::new(size),
            history: DamageHistory::new(size),
            probe_clear: None,
        }
    }

    /// The size of the buffers it draws.
    pub fn size(&self) -> Size<i32, Physical> {
        self.size
    }

    /// Starts over: the next probe finds everything new, the next frame is drawn whole, and no
    /// buffer counts as holding a frame.
    pub fn restart(&mut self) {
        *self = ScenePipeline::new(self.size, self.scale);
    }

    /// Whether this pipeline draws buffers of `size` at `scale`.
    pub fn fits(&self, size: Size<i32, Physical>, scale: Scale<f64>) -> bool {
        self.size == size && self.scale == scale
    }

    /// What changed in `elements` (front to back, on `clear`) since the last probe that found
    /// something; `None` when nothing did.
    pub fn probe<E: Element>(&mut self, elements: &[E], clear: Color32F) -> Option<Vec<Rectangle<i32, Physical>>> {
        if self.probe_clear.is_some_and(|last| last != clear) {
            self.probe = OutputDamageTracker::new(self.size, self.scale, Transform::Normal);
        }
        self.probe_clear = Some(clear);
        // A static tracker always has a mode.
        let (damage, _) = self.probe.damage_output(1, elements).ok()?;
        damage.filter(|damage| !damage.is_empty()).cloned()
    }

    /// Draws `elements` on `clear` into `target`, redrawing `stale` on top of what changed
    /// since the painter's last frame (see the module documentation).
    pub fn paint(
        &mut self,
        renderer: &mut VulkanRenderer,
        target: &mut VulkanTarget<'_>,
        elements: &[PaintElement<'_>],
        clear: Color32F,
        stale: Vec<Rectangle<i32, Physical>>,
    ) -> Result<SyncPoint, VulkanError> {
        self.injector.inject(stale);
        let paint: Vec<PaintElement<'_>> = std::iter::once(PaintElement::Injector(&self.injector))
            .chain(elements.iter().copied())
            .collect();
        match self.painter.render_output(renderer, target, 1, &paint, clear) {
            Ok(result) => Ok(result.sync),
            Err(DamageError::Rendering(err)) => Err(err),
            Err(DamageError::OutputNoMode(_)) => Err(VulkanError::Other("capture tracker without a mode".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::renderer::element::solid::SolidColorRenderElement;

    use super::*;
    use crate::{
        backend::render_elements::ColorManaged,
        color::{ImageDescription, OutputColorState},
    };

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    const SIZE: (i32, i32) = (100, 100);

    fn whole() -> Vec<Rectangle<i32, Physical>> {
        vec![Rectangle::from_size(SIZE.into())]
    }

    /// The damage of frame `n` in the tests: a distinct 1 × 1 pixel.
    fn frame_damage(n: i32) -> Vec<Rectangle<i32, Physical>> {
        vec![rect(n % 100, n / 100, 1, 1)]
    }

    #[test]
    fn an_unknown_buffer_is_redrawn_whole() {
        let mut history = DamageHistory::<u32>::new(SIZE.into());
        assert_eq!(history.stale(&1, &[], &[rect(0, 0, 5, 5)]), whole());
        history.record(1, whole());
        assert_eq!(history.stale(&2, &[], &[rect(0, 0, 5, 5)]), whole());
    }

    #[test]
    fn the_buffer_holding_the_last_frame_needs_only_what_is_new() {
        let mut history = DamageHistory::<u32>::new(SIZE.into());
        history.record(1, whole());
        let new = [rect(10, 10, 5, 5)];
        assert_eq!(history.stale(&1, &[], &new), new);
        // Recording it again (one buffer used over and over) keeps it that way.
        history.record(1, new.to_vec());
        assert_eq!(history.stale(&1, &[], &[rect(20, 20, 1, 1)]), [rect(20, 20, 1, 1)]);
    }

    #[test]
    fn rotating_buffers_get_the_damage_of_every_frame_they_missed() {
        for buffers in 2..=8u32 {
            let mut history = DamageHistory::<u32>::new(SIZE.into());
            // Fill every buffer once (each first fill is whole), then keep rotating.
            for frame in 0..40 {
                let buffer = frame as u32 % buffers;
                let new = frame_damage(frame);
                let stale = history.stale(&buffer, &[], &new);
                if frame < buffers as i32 {
                    assert_eq!(stale, whole(), "{buffers} buffers, frame {frame}: first use");
                } else {
                    // The buffer holds frame `frame - buffers`; it missed the frames in between.
                    let mut expected: Vec<_> = (frame - buffers as i32 + 1..frame).flat_map(frame_damage).collect();
                    expected.extend(new.iter().copied());
                    assert_eq!(stale, expected, "{buffers} buffers, frame {frame}");
                }
                history.record(buffer, new);
            }
        }
    }

    #[test]
    fn a_buffer_older_than_the_history_is_redrawn_whole() {
        let mut history = DamageHistory::<u32>::new(SIZE.into());
        history.record(1, whole());
        // HISTORY_FRAMES frames go elsewhere: buffer 1 missed all of them, which the history
        // still remembers.
        for frame in 0..HISTORY_FRAMES as i32 {
            history.record(2, frame_damage(frame));
        }
        let stale = history.stale(&1, &[], &[]);
        assert_eq!(stale, (0..HISTORY_FRAMES as i32).flat_map(frame_damage).collect::<Vec<_>>());
        // One more, and the oldest frame it missed is gone.
        history.record(2, frame_damage(99));
        assert_eq!(history.stale(&1, &[], &[]), whole());
        assert!(history.fills.len() <= HISTORY_FRAMES + 1, "old buffers are forgotten");
    }

    #[test]
    fn client_damage_is_added_and_everything_clipped() {
        let mut history = DamageHistory::<u32>::new(SIZE.into());
        history.record(1, whole());
        let client = [rect(90, 90, 50, 50), rect(0, 0, 0, 0)];
        let new = [rect(-5, -5, 10, 10)];
        assert_eq!(history.stale(&1, &client, &new), [rect(90, 90, 10, 10), rect(0, 0, 5, 5)]);
    }

    fn solid(id: &Id, x: i32, y: i32, commit: CommitCounter) -> SkarnRenderElement {
        let element = SolidColorRenderElement::new(
            id.clone(),
            rect(x, y, 10, 10),
            commit,
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        SkarnRenderElement::Solid(ColorManaged::new(element, ImageDescription::SDR_SRGB, &OutputColorState::SDR))
    }

    const CLEAR: Color32F = Color32F::new(0.0, 0.0, 0.0, 1.0);

    #[test]
    fn the_probe_finds_only_what_changed_since_it_last_found_something() {
        let mut pipeline = ScenePipeline::new(SIZE.into(), Scale::from(1.0));
        let id = Id::new();
        let scene = [solid(&id, 0, 0, CommitCounter::default())];
        assert_eq!(pipeline.probe(&scene, CLEAR), Some(whole()), "the first probe finds everything");
        assert_eq!(pipeline.probe(&scene, CLEAR), None, "nothing changed");
        assert_eq!(pipeline.probe(&scene, CLEAR), None, "still nothing");

        // Moved: the old and the new place.
        let moved = [solid(&id, 50, 50, CommitCounter::default())];
        let damage = pipeline.probe(&moved, CLEAR).expect("the move is new");
        assert!(damage.contains(&rect(50, 50, 10, 10)));
        assert!(damage.contains(&rect(0, 0, 10, 10)));
        assert_eq!(pipeline.probe(&moved, CLEAR), None);

        // Only the clear colour changed: everything.
        assert_eq!(pipeline.probe(&moved, Color32F::new(0.1, 0.1, 0.1, 1.0)), Some(whole()));
    }

    #[test]
    fn injected_damage_is_redrawn_once() {
        // The painter's damage is what `damage_output` computes for the same list.
        let mut tracker = OutputDamageTracker::new(SIZE, 1.0, Transform::Normal);
        let mut injector = DamageInjector::new(SIZE.into());
        let id = Id::new();
        let scene = solid(&id, 0, 0, CommitCounter::default());
        let damage = |tracker: &mut OutputDamageTracker, injector: &DamageInjector| {
            let list = [PaintElement::Injector(injector), PaintElement::Scene(&scene)];
            tracker.damage_output(1, &list).unwrap().0.cloned()
        };
        assert_eq!(damage(&mut tracker, &injector), Some(whole()), "the first frame is whole");
        assert_eq!(damage(&mut tracker, &injector), None, "the injector adds nothing by itself");

        injector.inject(vec![rect(40, 40, 20, 20)]);
        assert_eq!(damage(&mut tracker, &injector), Some(vec![rect(40, 40, 20, 20)]));
        assert_eq!(damage(&mut tracker, &injector), None, "reported once");

        injector.inject(Vec::new());
        assert_eq!(damage(&mut tracker, &injector), None);
    }
}
