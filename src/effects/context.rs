//! The backdrop cache of one output: [`BlurContext`] (contract §4.8, §5), the two phases that keep
//! every backdrop's picture current, and the pool and budgets that bound what it costs.
//!
//! A list builder asks the context for a [`BackdropElement`] per blurred surface
//! ([`BlurContext::element`]) and the display then runs two phases around the frame:
//!
//! * [`BlurContext::track`], CPU only, for every list built: for each job (a backdrop, or the one
//!   shared job of the xray backdrops of a plan) it asks a Smithay damage tracker what changed in
//!   the elements behind the backdrop, turns that into the backdrop's own damage (grown by the
//!   plan's reach and clipped to its shape, [`super::track::expand_damage`]) and leaves a pending
//!   job when `S` needs redrawing;
//! * [`BlurContext::execute`], GPU, right after `track` and before the frame is drawn: for each
//!   pending job, back to front, at most [`MAX_JOBS_PER_TURN`] of them, it draws the scene beneath
//!   into `S`, runs the blur chain over it and hands the picture to the backdrops. A job over the
//!   budget waits one turn: its picture stays valid but a frame stale, and the next `track` damages
//!   it again so that nothing is lost.
//!
//! The GPU is a [`BlurGpu`]: the real one ([`RenderGpu`]) wraps the renderer; tests run the whole
//! logic over a fake that records its calls. Nothing here owns a timer or asks for a repaint: a
//! backdrop whose beneath did not change costs neither GPU nor CPU (contract §5.6); memory is given
//! back lazily, the next time a list is tracked after [`IDLE_FREE`].
//!
//! # Limits (contract §7.3)
//!
//! [`MAX_BACKDROPS`] backdrops and a blurred area of four times the output's per list, at most
//! [`MAX_BLUR_BYTES`] of images per context (the pool is evicted to fit), [`MAX_JOBS_PER_TURN`] jobs
//! per turn. A request beyond a limit is refused (no element, the surface is drawn without blur)
//! and Skarn says so once per surface.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        element::{Element, Id},
        Bind, Color32F,
    },
    utils::{Physical, Rectangle, Scale, Size},
};
use tracing::{debug, warn};

use super::{
    backdrop::{bounding_box, BackdropElement, BackdropRequest, BackdropState},
    stats::{timing_enabled, BackdropInfo, EffectsStats, GpuTime, LogGate},
    track::{area, beneath, bucket, expand_damage, tidy, Beneath},
};
use crate::{
    backend::render_elements::{ColorManaged, SkarnRenderElement},
    capture::pipeline::{PaintElement, ScenePipeline},
    color::OutputColorState,
    render::{
        blur::{working_state, BlurImages, BlurLook, BlurPlan},
        CornerClip, VulkanRenderer, VulkanTexture,
    },
};

/// Jobs one turn runs; the rest wait for the next (contract §5.2). A job is an `S` draw and a chain:
/// two slots of the renderer's ring, and eight of them plus a display frame would need more than
/// the ring's sixteen.
pub const MAX_JOBS_PER_TURN: usize = 6;

/// Backdrops one list may hold.
pub const MAX_BACKDROPS: usize = 16;

/// The blurred area one list may hold, as a multiple of the output's area.
pub const MAX_AREA_FACTOR: i64 = 4;

/// The video memory the images of one context may take, pool included.
pub const MAX_BLUR_BYTES: usize = 768 << 20;

/// How long an unused image waits in the pool before it is freed.
pub const IDLE_FREE: Duration = Duration::from_secs(5);

/// Bytes per texel of the working format (four half floats).
const BYTES_PER_TEXEL: usize = 8;

/// The images of one blur as the context sees them.
pub trait BlurImage {
    /// The allocated size of `S`.
    fn size(&self) -> Size<i32, Physical>;
    /// The deepest level the images hold.
    fn levels(&self) -> u32;
    /// The video memory taken.
    fn bytes(&self) -> usize;
    /// `B`, the texture the composite samples (a fake has none).
    fn texture(&self) -> Option<VulkanTexture>;
}

impl BlurImage for BlurImages {
    fn size(&self) -> Size<i32, Physical> {
        BlurImages::size(self)
    }

    fn levels(&self) -> u32 {
        BlurImages::levels(self)
    }

    fn bytes(&self) -> usize {
        BlurImages::bytes(self)
    }

    fn texture(&self) -> Option<VulkanTexture> {
        Some(self.backdrop().clone())
    }
}

/// What the context needs of the GPU: allocate images, draw the scene into `S`, run the chain.
pub(crate) trait BlurGpu {
    type Images: BlurImage;

    /// Images for a region of `size` (already a multiple of the coarsest block) with `levels` down
    /// passes.
    fn allocate(&mut self, size: Size<i32, Physical>, levels: u32) -> Result<Self::Images, String>;

    /// Draws `beneath` (relocated to the region's corner) on `clear`, which is the display's clear
    /// colour as it is (the renderer converts it to the working state as it converts every source),
    /// into `S`
    /// with `scene`'s painter: only what changed since its last frame.
    fn paint(
        &mut self,
        images: &mut Self::Images,
        scene: &mut ScenePipeline,
        beneath: &[Beneath<'_>],
        clear: Color32F,
    ) -> Result<(), String>;

    /// Runs the blur chain over the `valid` part of `S`.
    fn chain(&mut self, images: &Self::Images, plan: &BlurPlan, valid: Size<i32, Physical>) -> Result<(), String>;

    /// The GPU time in nanoseconds of the chains the GPU has finished since the last call
    /// (`SKARN_EFFECTS_TIMING=1`; nothing is asked of a GPU that is not timing).
    fn take_timings(&mut self) -> Vec<u64> {
        Vec::new()
    }
}

/// The real GPU: the display's renderer, and the colour state of the output the list is for.
pub struct RenderGpu<'a> {
    pub renderer: &'a mut VulkanRenderer,
    pub color: OutputColorState,
}

impl BlurGpu for RenderGpu<'_> {
    type Images = BlurImages;

    fn allocate(&mut self, size: Size<i32, Physical>, levels: u32) -> Result<BlurImages, String> {
        self.renderer.blur_images(size, levels).map_err(|err| err.to_string())
    }

    fn paint(
        &mut self,
        images: &mut BlurImages,
        scene: &mut ScenePipeline,
        beneath: &[Beneath<'_>],
        clear: Color32F,
    ) -> Result<(), String> {
        // The scene goes into `S` as linear light: the renderer converts every source to the working
        // state while it is told so, and is given the display's state back afterwards.
        self.renderer.set_output_color(working_state(&self.color));
        let elements: Vec<PaintElement<'_>> = beneath.iter().copied().map(PaintElement::Beneath).collect();
        let result = match self.renderer.bind(images.scene_mut()) {
            Ok(mut target) => scene
                .paint(self.renderer, &mut target, &elements, clear, Vec::new())
                .map(|_| ())
                .map_err(|err| err.to_string()),
            Err(err) => Err(err.to_string()),
        };
        self.renderer.set_output_color(self.color);
        result
    }

    fn chain(&mut self, images: &BlurImages, plan: &BlurPlan, valid: Size<i32, Physical>) -> Result<(), String> {
        self.renderer
            .blur_chain(images, plan, valid)
            .map_err(|err| err.to_string())
    }

    fn take_timings(&mut self) -> Vec<u64> {
        self.renderer.take_chain_timings()
    }
}

/// What the lists of this context are drawn for.
#[derive(Clone, Copy, Debug)]
pub struct ListSpec {
    /// The list's scale.
    pub scale: Scale<f64>,
    /// The size of the list's space: the output's mode before the output's transform.
    pub size: Size<i32, Physical>,
    /// The output's colour state.
    pub color: OutputColorState,
}

/// Why a job ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The backdrop is new.
    New,
    /// Its region, plan, scale, colour state or the renderer changed.
    Key,
    /// What is beneath it changed.
    Beneath,
}

impl Reason {
    /// The word the log and `effects-state` use.
    pub fn name(self) -> &'static str {
        match self {
            Reason::New => "new",
            Reason::Key => "key",
            Reason::Beneath => "beneath",
        }
    }
}

/// What the counters say (contract §9.2; [`BlurContext::snapshot`] shows them, `effects-state`
/// and the `skarn::effects` log carry them out).
#[derive(Clone, Debug, Default)]
pub struct BlurStats {
    /// Jobs run (an `S` draw and a chain).
    pub jobs: u64,
    /// The area of the regions the jobs processed, pixels.
    pub job_pixels: u64,
    /// Backdrop-frames that needed no job.
    pub cache_hits: u64,
    /// Jobs that waited a turn for the budget.
    pub budget_deferred: u64,
    /// Images taken from the pool.
    pub pool_hits: u64,
    /// Images allocated.
    pub pool_misses: u64,
    /// Requests refused by a limit.
    pub refused: u64,
    /// Jobs or allocations that failed.
    pub failures: u64,
    /// The reasons of the most recent jobs, newest last.
    pub reasons: Vec<Reason>,
}

/// What [`BlurContext::track`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tracked {
    /// Backdrops in the list.
    pub backdrops: usize,
    /// Jobs waiting for [`BlurContext::execute`].
    pub pending: usize,
}

/// What [`BlurContext::execute`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Executed {
    /// Jobs run.
    pub jobs: usize,
    /// Jobs left for the next turn by the budget: the caller owes a repaint.
    pub deferred: usize,
    /// Jobs that failed (they try again when something changes).
    pub failed: usize,
}

/// What one job redraws.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dirty {
    /// All of `S`.
    All,
    /// These rectangles (output coordinates), merged over turns.
    Rects(Vec<Rectangle<i32, Physical>>),
}

/// The share of a job: a backdrop's own, or the one xray slot of a plan.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum JobKey {
    Own(Id),
    Xray { levels: u32, offset: u32, reach: u32 },
}

/// Everything the picture depends on apart from what is beneath (contract §5.4).
#[derive(Clone, Debug, PartialEq)]
struct Key {
    /// The region `S` holds.
    rs: Rectangle<i32, Physical>,
    /// The size of the images.
    alloc: Size<i32, Physical>,
    plan: BlurPlan,
    scale: u64,
    color: OutputColorState,
    generation: u64,
}

struct Job<I> {
    key: Option<Key>,
    images: Option<I>,
    scene: Option<ScenePipeline>,
    pending: Option<Dirty>,
    reason: Reason,
    // The last track's view, which `execute` draws from.
    rs: Rectangle<i32, Physical>,
    alloc: Size<i32, Physical>,
    plan: BlurPlan,
    start: usize,
    skip: Vec<Id>,
    members: Vec<Rc<RefCell<BackdropState>>>,
    seen: u64,
}

impl<I> Job<I> {
    fn new() -> Job<I> {
        Job {
            key: None,
            images: None,
            scene: None,
            pending: None,
            reason: Reason::New,
            rs: Rectangle::default(),
            alloc: Size::default(),
            plan: BlurPlan::new(1.0, 1, 1.0),
            start: 0,
            skip: Vec::new(),
            members: Vec::new(),
            seen: 0,
        }
    }
}

/// What the context keeps of a surface's backdrop between lists.
struct Backdrop {
    /// The element's id.
    id: Id,
    state: Rc<RefCell<BackdropState>>,
    /// The shape and look of the last list, to tell what changed.
    shape: Vec<Rectangle<i32, Physical>>,
    look: Option<BlurLook>,
    /// The list it was last asked for in.
    turn: u64,
    /// What `effects-state` says of it: the plan, `xray` and the alpha of the last request.
    plan: BlurPlan,
    xray: bool,
    alpha: f32,
}

struct Pooled<I> {
    images: I,
    since: Instant,
}

/// The backdrops of one output (or of one capture pipeline): their pictures and what keeps them
/// current. See the module documentation.
pub struct BlurContext<I: BlurImage = BlurImages> {
    spec: Option<ListSpec>,
    backdrops: HashMap<Id, Backdrop>,
    jobs: HashMap<JobKey, Job<I>>,
    /// The jobs of the last track, in the order they run: farthest back first.
    order: Vec<JobKey>,
    pool: Vec<Pooled<I>>,
    stats: BlurStats,
    /// The output (or capture) the context is for, as the log names it.
    name: String,
    /// `SKARN_EFFECTS_TIMING=1`: the GPU's chain times are read back and reported.
    timing: bool,
    gpu: GpuTime,
    /// The rate limit of the `skarn::effects` line.
    log: LogGate,
    /// Moves on when the renderer's images may be gone (a session resume, a device reset).
    generation: u64,
    /// The number of the list being built.
    turn: u64,
    // What the list being built has asked for so far.
    admitted: usize,
    admitted_area: i64,
    admitted_bytes: usize,
    warned: HashSet<Id>,
}

impl<I: BlurImage> Default for BlurContext<I> {
    fn default() -> Self {
        BlurContext {
            spec: None,
            backdrops: HashMap::new(),
            jobs: HashMap::new(),
            order: Vec::new(),
            pool: Vec::new(),
            stats: BlurStats::default(),
            name: String::new(),
            timing: timing_enabled(),
            gpu: GpuTime::default(),
            log: LogGate::default(),
            generation: 1,
            turn: 0,
            admitted: 0,
            admitted_area: 0,
            admitted_bytes: 0,
            warned: HashSet::new(),
        }
    }
}

/// The bytes of the images of a region of `alloc` with `levels` down passes.
fn image_bytes(alloc: Size<i32, Physical>, levels: u32) -> usize {
    let mut total = 0usize;
    for level in 0..=levels {
        total += (alloc.w >> level).max(1) as usize * (alloc.h >> level).max(1) as usize * BYTES_PER_TEXEL;
    }
    total
}

/// The region a job keeps: an xray slot grows with its members and gives space back only when a
/// lot of it is unused, so that a bar that resizes or a second one that appears does not make the
/// slot jump about; any other job holds exactly what it needs.
fn settle_region(
    previous: Option<Rectangle<i32, Physical>>,
    need: Rectangle<i32, Physical>,
    shared: bool,
) -> Rectangle<i32, Physical> {
    let Some(previous) = previous.filter(|_| shared) else {
        return need;
    };
    if previous.contains_rect(need) {
        if area(need.size) * 5 >= area(previous.size) * 3 {
            previous
        } else {
            need
        }
    } else {
        need.merge(previous)
    }
}

/// The size of the images for a region of `rs`: what the job has if it still fits and is not
/// wasteful (more than 60 % used), else the region's bucket.
fn choose_alloc(previous: Option<Size<i32, Physical>>, rs: Size<i32, Physical>) -> Size<i32, Physical> {
    match previous {
        Some(have) if have.w >= rs.w && have.h >= rs.h && area(rs) * 5 >= area(have) * 3 => have,
        _ => bucket(rs),
    }
}

impl<I: BlurImage> BlurContext<I> {
    /// A context with nothing in it.
    pub fn new() -> Self {
        Self::default()
    }

    /// A context for the output called `name`, which is how its log lines say whose they are.
    pub fn named(name: impl Into<String>) -> Self {
        BlurContext {
            name: name.into(),
            ..Self::default()
        }
    }

    /// The counters.
    pub fn stats(&self) -> &BlurStats {
        &self.stats
    }

    /// The GPU time of the chains (all zero unless `SKARN_EFFECTS_TIMING=1`).
    pub fn gpu_time(&self) -> GpuTime {
        self.gpu
    }

    /// Whether the GPU's chain times are being read back.
    #[cfg(test)]
    fn set_timing(&mut self, on: bool) {
        self.timing = on;
    }

    /// Adds the GPU times (nanoseconds) of chains the GPU has finished.
    pub fn record_timings(&mut self, timings: &[u64]) {
        for ns in timings {
            self.gpu.record(*ns);
        }
    }

    /// Zeroes the counters and the GPU time (`effects-state` with `reset`); what is live (the
    /// backdrops, the images, the generation) is untouched.
    pub fn reset_stats(&mut self) {
        self.stats = BlurStats::default();
        self.gpu = GpuTime::default();
    }

    /// Everything `effects-state` says of this output (see [`EffectsStats`]).
    pub fn snapshot(&self) -> EffectsStats {
        let mut list: Vec<BackdropInfo> = self
            .backdrops
            .iter()
            .map(|(owner, record)| {
                let job = self
                    .jobs
                    .values()
                    .find(|job| job.members.iter().any(|member| Rc::ptr_eq(member, &record.state)));
                let (state, reason) = match job {
                    Some(job) if job.pending.is_some() => ("pending", job.key.as_ref().map(|_| job.reason)),
                    Some(job) if job.key.is_some() => ("current", Some(job.reason)),
                    _ => ("none", None),
                };
                BackdropInfo {
                    owner: format!("{:?}", owner),
                    shape: record.shape.iter().map(|rect| (*rect).into()).collect(),
                    levels: record.plan.levels,
                    offset: record.plan.offset,
                    reach: record.plan.reach,
                    xray: record.xray,
                    alpha: record.alpha,
                    state,
                    reason: reason.map(Reason::name),
                }
            })
            .collect();
        list.sort_by(|a, b| {
            let key = |info: &BackdropInfo| (info.shape.first().map(|r| (r.y, r.x)), info.owner.clone());
            key(a).cmp(&key(b))
        });
        EffectsStats {
            backdrops: self.backdrops.len(),
            planned_jobs: self.order.len(),
            jobs: self.stats.jobs,
            job_pixels: self.stats.job_pixels,
            cache_hits: self.stats.cache_hits,
            budget_deferred: self.stats.budget_deferred,
            pool_hits: self.stats.pool_hits,
            pool_misses: self.stats.pool_misses,
            pooled: self.pool.len(),
            allocated_bytes: self.allocated_bytes(),
            refusals: self.stats.refused,
            failures: self.stats.failures,
            reasons: self.stats.reasons.iter().copied().map(Reason::name).collect(),
            generation: self.generation,
            timing: self.timing,
            gpu: self.gpu,
            list,
        }
    }

    /// The video memory the images take, the pool's included.
    pub fn allocated_bytes(&self) -> usize {
        let used: usize = self
            .jobs
            .values()
            .filter_map(|job| job.images.as_ref())
            .map(BlurImage::bytes)
            .sum();
        used + self.pool.iter().map(|pooled| pooled.images.bytes()).sum::<usize>()
    }

    /// The images waiting in the pool.
    pub fn pooled(&self) -> usize {
        self.pool.len()
    }

    /// The backdrops the last list held.
    pub fn backdrops(&self) -> usize {
        self.backdrops.len()
    }

    /// Jobs the last track found (an xray slot is one).
    pub fn jobs(&self) -> usize {
        self.order.len()
    }

    /// The generation of the renderer's images.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Starts a list for `spec`: what the next [`BlurContext::element`]s are for, and the
    /// accounting of the limits begins again.
    pub fn begin(&mut self, spec: ListSpec) {
        self.spec = Some(spec);
        self.turn += 1;
        self.admitted = 0;
        self.admitted_area = 0;
        self.admitted_bytes = 0;
    }

    /// A backdrop for `request`, wrapped as the list wants it (`corner` rounds it): `None` when a
    /// limit refuses it or the region is off the output. The element is stable per owner, and its
    /// damage and picture persist with it.
    pub fn element(&mut self, request: BackdropRequest, corner: Option<CornerClip>) -> Option<SkarnRenderElement> {
        let spec = self.spec?;
        let shape_area: i64 = request.shape.iter().map(|rect| area(rect.size)).sum();
        if request.shape.is_empty() || shape_area == 0 {
            return None;
        }
        let plan = BlurPlan::new(request.params.size, request.params.passes, spec.scale.x);
        let output = Rectangle::from_size(spec.size);
        let rs = plan.input_region(bounding_box(&request.shape), output)?;
        let bytes = image_bytes(bucket(rs.size), plan.levels);
        let refusal = if self.admitted >= MAX_BACKDROPS {
            Some("more backdrops than the limit of one list")
        } else if self.admitted_area + shape_area > MAX_AREA_FACTOR * area(spec.size) {
            Some("more blurred area than four times the output's")
        } else if self.admitted_bytes + bytes > MAX_BLUR_BYTES {
            Some("more video memory than the blur may use")
        } else {
            None
        };
        if let Some(why) = refusal {
            self.stats.refused += 1;
            // Once per surface, and never an unbounded list of them.
            if self.warned.len() > 256 {
                self.warned.clear();
            }
            if self.warned.insert(request.owner.clone()) {
                warn!("a surface is drawn without blur: {why}");
            }
            return None;
        }
        self.admitted += 1;
        self.admitted_area += shape_area;
        self.admitted_bytes += bytes;
        let record = self.backdrops.entry(request.owner.clone()).or_insert_with(|| Backdrop {
            id: Id::new(),
            state: Rc::new(RefCell::new(BackdropState::default())),
            shape: Vec::new(),
            look: None,
            turn: 0,
            plan,
            xray: request.params.xray,
            alpha: request.alpha,
        });
        record.turn = self.turn;
        record.plan = plan;
        record.xray = request.params.xray;
        record.alpha = request.alpha;
        let working = working_state(&spec.color).description;
        let element = BackdropElement::new(record.id.clone(), request, plan, working, record.state.clone());
        Some(SkarnRenderElement::Backdrop(
            ColorManaged::new(element, working, &spec.color).with_corner(corner),
        ))
    }

    /// Phase one (CPU only): what changed beneath each backdrop of `elements`, the list the display
    /// is about to draw (front to back, padded), whose elements behind `xray_start` are the ones
    /// below every window; `clear` is the colour the display clears to.
    ///
    /// Bumps each backdrop element's damage and leaves the jobs [`BlurContext::execute`] has to run.
    /// Also gives back what nothing uses any more: backdrops that were not in this list, images
    /// unused for [`IDLE_FREE`].
    pub fn track(
        &mut self,
        elements: &[SkarnRenderElement],
        xray_start: usize,
        clear: Color32F,
        now: Instant,
    ) -> Tracked {
        let Some(spec) = self.spec else {
            return Tracked::default();
        };
        self.purge_pool(now);
        let output = Rectangle::from_size(spec.size);
        let scale_bits = spec.scale.x.to_bits();

        let found: Vec<(usize, &BackdropElement)> = elements
            .iter()
            .enumerate()
            .filter_map(|(index, element)| match element {
                SkarnRenderElement::Backdrop(backdrop) => Some((index, backdrop.inner())),
                _ => None,
            })
            .collect();

        // One job per backdrop, except the xray ones (above the windows' level in the list), which
        // share one per plan.
        let mut planned: Vec<(JobKey, usize, Vec<usize>)> = Vec::new();
        for (n, (index, element)) in found.iter().enumerate() {
            let (key, start) = if element.xray() && *index < xray_start {
                let plan = element.plan();
                let key = JobKey::Xray {
                    levels: plan.levels,
                    offset: plan.offset.to_bits(),
                    reach: plan.reach,
                };
                (key, xray_start)
            } else {
                (JobKey::Own(element.owner().clone()), index + 1)
            };
            match planned.iter_mut().find(|(existing, _, _)| *existing == key) {
                Some((_, _, members)) => members.push(n),
                None => planned.push((key, start, vec![n])),
            }
        }
        // Farthest back first: a backdrop beneath another is tracked (and later run) before it, so
        // the damage of the lower reaches the upper in the same turn.
        planned.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2[0].cmp(&a.2[0])));

        self.order.clear();
        let mut pending = 0;
        for (key, start, members) in planned {
            let elements_of: Vec<&BackdropElement> = members.iter().map(|n| found[*n].1).collect();
            let plan = elements_of[0].plan();
            let need = bounding_box(&elements_of.iter().map(|e| bounding_box(e.shape())).collect::<Vec<_>>());
            let shared = matches!(key, JobKey::Xray { .. });
            let Some(region) = plan.input_region(need, output) else {
                for element in &elements_of {
                    element.state().borrow_mut().withdraw();
                }
                continue;
            };
            let job = self.jobs.entry(key.clone()).or_insert_with(Job::new);
            let region = settle_region(job.key.as_ref().map(|key| key.rs), region, shared);
            let alloc = choose_alloc(job.key.as_ref().map(|key| key.alloc), region.size);
            let wanted = Key {
                rs: region,
                alloc,
                plan,
                scale: scale_bits,
                color: spec.color,
                generation: self.generation,
            };
            let first = job.key.is_none();
            let changed = job.key.as_ref() != Some(&wanted);
            if changed {
                // Everything the picture depends on moved: a new pair of trackers sees the whole
                // scene as new, and so does the backdrop's damage.
                job.scene = Some(ScenePipeline::new(alloc, spec.scale));
                job.pending = Some(Dirty::All);
                job.reason = if first { Reason::New } else { Reason::Key };
                job.key = Some(wanted);
            }
            job.rs = region;
            job.alloc = alloc;
            job.plan = plan;
            job.start = start;
            job.skip = elements_of.iter().map(|element| element.id().clone()).collect();
            job.members = elements_of.iter().map(|element| element.state().clone()).collect();
            job.seen = self.turn;

            let list = beneath(elements, start, region, spec.scale, &job.skip);
            let probed = job.scene.as_mut().and_then(|scene| scene.probe(&list, clear));
            if let Some(found) = probed {
                let inside: Vec<Rectangle<i32, Physical>> = found
                    .into_iter()
                    .filter_map(|rect| Rectangle::new(rect.loc + region.loc, rect.size).intersection(region))
                    .filter(|rect| !rect.is_empty())
                    .collect();
                if !inside.is_empty() {
                    match &mut job.pending {
                        Some(Dirty::All) => {}
                        Some(Dirty::Rects(rects)) => rects.extend(inside),
                        None => {
                            job.reason = Reason::Beneath;
                            job.pending = Some(Dirty::Rects(inside));
                        }
                    }
                }
            }

            // The backdrops' own damage: what is pending (a deferred job's too), grown by the
            // reach; the whole shape when the picture was made anew or the shape or the look moved.
            for element in &elements_of {
                let Some(record) = self.backdrops.get_mut(element.owner()) else {
                    continue;
                };
                let mut damage: Vec<Rectangle<i32, Physical>> = match &job.pending {
                    None => Vec::new(),
                    Some(Dirty::All) => element.shape().to_vec(),
                    Some(Dirty::Rects(rects)) => expand_damage(rects, plan.reach as i32, element.shape()),
                };
                let shape_moved = record.shape != element.shape();
                if shape_moved {
                    // Where it was is damaged by Smithay's own geometry rule; what stays inside the new
                    // shape is ours.
                    damage.extend(record.shape.iter().flat_map(|old| {
                        element
                            .shape()
                            .iter()
                            .filter_map(|new| old.intersection(*new))
                            .collect::<Vec<_>>()
                    }));
                }
                if shape_moved || record.look != Some(element.look()) {
                    damage.extend(element.shape().iter().copied());
                }
                record.shape = element.shape().to_vec();
                record.look = Some(element.look());
                record.state.borrow_mut().add_damage(tidy(damage, element.shape()));
            }
            if job.pending.is_some() {
                pending += 1;
            } else {
                self.stats.cache_hits += elements_of.len() as u64;
            }
            self.order.push(key);
        }

        // What this list does not show is given back: its backdrops and their images, at once (the
        // pool keeps the images for their next use).
        let turn = self.turn;
        self.backdrops.retain(|_, record| record.turn == turn);
        let gone: Vec<JobKey> = self
            .jobs
            .iter()
            .filter(|(_, job)| job.seen != turn)
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            if let Some(job) = self.jobs.remove(&key) {
                if let Some(images) = job.images {
                    self.pool.push(Pooled { images, since: now });
                }
            }
        }
        Tracked {
            backdrops: found.len(),
            pending,
        }
    }

    /// Phase two (GPU): runs the pending jobs of the last [`BlurContext::track`], farthest back
    /// first and at most [`MAX_JOBS_PER_TURN`] of them. `elements` and `clear` are the list and the
    /// colour `track` saw.
    pub(crate) fn execute<G: BlurGpu<Images = I>>(
        &mut self,
        gpu: &mut G,
        elements: &[SkarnRenderElement],
        clear: Color32F,
        now: Instant,
    ) -> Executed {
        let Some(spec) = self.spec else {
            return Executed::default();
        };
        let started = Instant::now();
        let mut done = Executed::default();
        let mut pixels = 0u64;
        for key in self.order.clone() {
            if self.jobs.get(&key).map_or(true, |job| job.pending.is_none()) {
                continue;
            }
            if done.jobs >= MAX_JOBS_PER_TURN {
                done.deferred += 1;
                self.stats.budget_deferred += 1;
                continue;
            }
            let Some(mut job) = self.jobs.remove(&key) else {
                continue;
            };
            match self.run(gpu, &mut job, elements, spec, clear, now) {
                Ok(()) => {
                    done.jobs += 1;
                    pixels += area(job.rs.size) as u64;
                    self.stats.jobs += 1;
                    self.stats.job_pixels += area(job.rs.size) as u64;
                    self.stats.reasons.push(job.reason);
                    if self.stats.reasons.len() > 8 {
                        self.stats.reasons.remove(0);
                    }
                }
                Err(why) => {
                    done.failed += 1;
                    self.stats.failures += 1;
                    warn!("a backdrop could not be blurred: {why}");
                    // Whatever half-happened, the next track starts the picture again.
                    job.key = None;
                    job.scene = None;
                    for state in &job.members {
                        state.borrow_mut().withdraw();
                    }
                }
            }
            self.jobs.insert(key, job);
        }
        // The chains the GPU has finished since the last turn (the ones just submitted are read
        // with a later job: nothing waits, and an idle desktop reads nothing).
        if self.timing {
            self.record_timings(&gpu.take_timings());
        }
        if done.jobs > 0 {
            self.log_batch(&done, pixels, started.elapsed());
        }
        done
    }

    /// The `skarn::effects` line of one batch of jobs: at most one per [`super::stats::LOG_INTERVAL`]
    /// at `debug` (the lines left out are counted in the next), every batch at `trace`.
    fn log_batch(&mut self, done: &Executed, pixels: u64, cpu: Duration) {
        if !tracing::enabled!(target: "skarn::effects", tracing::Level::DEBUG) {
            return;
        }
        let unlimited = tracing::enabled!(target: "skarn::effects", tracing::Level::TRACE);
        let Some(skipped) = self.log.admit(Instant::now(), unlimited) else {
            return;
        };
        let gpu_ms = if self.gpu.chains > 0 {
            format!("{:.3}", self.gpu.last_ns as f64 / 1e6)
        } else {
            "-".to_string()
        };
        debug!(
            target: "skarn::effects",
            output = %self.name,
            backdrops = self.backdrops.len(),
            jobs = done.jobs,
            px = pixels,
            deferred = done.deferred,
            reason = self.stats.reasons.last().map_or("-", |reason| reason.name()),
            cpu_us = cpu.as_micros() as u64,
            gpu_ms = %gpu_ms,
            skipped_lines = skipped,
            "blur jobs"
        );
    }

    /// One job: images, `S`, the chain, the picture handed to the backdrops.
    fn run<G: BlurGpu<Images = I>>(
        &mut self,
        gpu: &mut G,
        job: &mut Job<I>,
        elements: &[SkarnRenderElement],
        spec: ListSpec,
        clear: Color32F,
        now: Instant,
    ) -> Result<(), String> {
        let (alloc, levels) = (job.alloc, job.plan.levels);
        let fits = job
            .images
            .as_ref()
            .is_some_and(|images| images.size() == alloc && images.levels() == levels);
        if !fits {
            if let Some(old) = job.images.take() {
                self.pool.push(Pooled {
                    images: old,
                    since: now,
                });
            }
            job.images = Some(self.acquire(gpu, alloc, levels)?);
        }
        let scene = job.scene.as_mut().ok_or("a job without its trackers")?;
        let images = job.images.as_mut().ok_or("a job without images")?;
        let list = beneath(elements, job.start, job.rs, spec.scale, &job.skip);
        gpu.paint(images, scene, &list, clear)?;
        gpu.chain(images, &job.plan, job.rs.size)?;
        let texture = images.texture();
        for state in &job.members {
            state.borrow_mut().publish(texture.clone(), job.rs.loc);
        }
        job.pending = None;
        Ok(())
    }

    /// Images of `size` with `levels`: from the pool, or new once the pool has been emptied as far
    /// as the byte cap asks.
    fn acquire<G: BlurGpu<Images = I>>(
        &mut self,
        gpu: &mut G,
        size: Size<i32, Physical>,
        levels: u32,
    ) -> Result<I, String> {
        if let Some(at) = self
            .pool
            .iter()
            .position(|pooled| pooled.images.size() == size && pooled.images.levels() == levels)
        {
            self.stats.pool_hits += 1;
            return Ok(self.pool.swap_remove(at).images);
        }
        self.stats.pool_misses += 1;
        let bytes = image_bytes(size, levels);
        // Oldest first: what has waited longest goes.
        self.pool.sort_by_key(|pooled| pooled.since);
        while self.allocated_bytes() + bytes > MAX_BLUR_BYTES && !self.pool.is_empty() {
            self.pool.remove(0);
        }
        if self.allocated_bytes() + bytes > MAX_BLUR_BYTES {
            return Err("the images would take more video memory than the blur may use".into());
        }
        gpu.allocate(size, levels)
    }

    /// Frees the pooled images that waited longer than [`IDLE_FREE`].
    fn purge_pool(&mut self, now: Instant) {
        self.pool
            .retain(|pooled| now.saturating_duration_since(pooled.since) < IDLE_FREE);
    }

    /// Gives everything back: no backdrop, no image. What `[blur] enabled = false` and a device
    /// without the blur's formats come to: the backdrops leave the list and Smithay damages where
    /// they were.
    pub fn release_all(&mut self) {
        if self.backdrops.is_empty() && self.jobs.is_empty() && self.pool.is_empty() {
            return;
        }
        for record in self.backdrops.values() {
            record.state.borrow_mut().withdraw();
        }
        self.backdrops.clear();
        self.jobs.clear();
        self.order.clear();
        self.pool.clear();
    }

    /// The renderer's images may be gone (the session was resumed, the device was reset): forget
    /// them all and draw every picture again. Each backdrop's damage starts afresh, so the next
    /// frame redraws them whole.
    pub fn invalidate(&mut self) {
        self.generation += 1;
        self.jobs.clear();
        self.order.clear();
        self.pool.clear();
        for record in self.backdrops.values() {
            let mut state = record.state.borrow_mut();
            state.withdraw();
            state.reset_damage();
        }
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::renderer::{
        element::{solid::SolidColorRenderElement, Kind},
        utils::CommitCounter,
    };

    use super::*;
    use crate::effects::{
        config::BlurConfig,
        rules::{BlurOverrides, BlurParams},
        track::grow,
    };

    const CLEAR: Color32F = Color32F::new(0.1, 0.1, 0.12, 1.0);
    const SCALE: Scale<f64> = Scale { x: 1.0, y: 1.0 };

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// What a fake GPU was asked to do, in order.
    #[derive(Clone, Debug, PartialEq)]
    enum Call {
        Allocate(Size<i32, Physical>, u32),
        Paint {
            size: Size<i32, Physical>,
            beneath: Vec<Id>,
        },
        Chain {
            levels: u32,
            valid: Size<i32, Physical>,
        },
    }

    struct FakeImages {
        size: Size<i32, Physical>,
        levels: u32,
    }

    impl BlurImage for FakeImages {
        fn size(&self) -> Size<i32, Physical> {
            self.size
        }

        fn levels(&self) -> u32 {
            self.levels
        }

        fn bytes(&self) -> usize {
            image_bytes(self.size, self.levels)
        }

        fn texture(&self) -> Option<VulkanTexture> {
            None
        }
    }

    #[derive(Default)]
    struct FakeGpu {
        calls: Vec<Call>,
        fail_chain: bool,
        /// What the fake's timestamps say, read once.
        timings: Vec<u64>,
        /// How often the context asked for them.
        timing_asks: usize,
    }

    impl FakeGpu {
        fn chains(&self) -> usize {
            self.calls
                .iter()
                .filter(|call| matches!(call, Call::Chain { .. }))
                .count()
        }

        fn allocations(&self) -> usize {
            self.calls
                .iter()
                .filter(|call| matches!(call, Call::Allocate(..)))
                .count()
        }
    }

    impl BlurGpu for FakeGpu {
        type Images = FakeImages;

        fn allocate(&mut self, size: Size<i32, Physical>, levels: u32) -> Result<FakeImages, String> {
            self.calls.push(Call::Allocate(size, levels));
            Ok(FakeImages { size, levels })
        }

        fn paint(
            &mut self,
            images: &mut FakeImages,
            _scene: &mut ScenePipeline,
            beneath: &[Beneath<'_>],
            _clear: Color32F,
        ) -> Result<(), String> {
            self.calls.push(Call::Paint {
                size: images.size,
                beneath: beneath.iter().map(|element| element.id().clone()).collect(),
            });
            Ok(())
        }

        fn chain(&mut self, images: &FakeImages, plan: &BlurPlan, valid: Size<i32, Physical>) -> Result<(), String> {
            if self.fail_chain {
                return Err("the fake chain failed".into());
            }
            assert!(plan.levels <= images.levels);
            self.calls.push(Call::Chain {
                levels: plan.levels,
                valid,
            });
            Ok(())
        }

        fn take_timings(&mut self) -> Vec<u64> {
            self.timing_asks += 1;
            std::mem::take(&mut self.timings)
        }
    }

    fn solid(id: &Id, at: Rectangle<i32, Physical>, commit: usize) -> SkarnRenderElement {
        let element = SolidColorRenderElement::new(
            id.clone(),
            at,
            CommitCounter::from(commit),
            Color32F::new(1.0, 0.0, 0.0, 1.0),
            Kind::Unspecified,
        );
        SkarnRenderElement::Solid(ColorManaged::passthrough(element, &OutputColorState::SDR))
    }

    fn params(size: f32, xray: bool) -> BlurParams {
        BlurParams {
            size,
            xray,
            ..BlurOverrides::default().over(&BlurConfig::default())
        }
    }

    fn request(owner: &Id, shape: &[Rectangle<i32, Physical>], params: BlurParams) -> BackdropRequest {
        BackdropRequest {
            owner: owner.clone(),
            shape: shape.to_vec(),
            params,
            alpha: 1.0,
        }
    }

    /// A world for the tests: one context over a fake GPU, lists of 1000 x 800 at scale 1.
    struct World {
        ctx: BlurContext<FakeImages>,
        gpu: FakeGpu,
        now: Instant,
        spec: ListSpec,
    }

    /// One turn: the list that was built, and what the two phases did.
    struct Turn {
        list: Vec<SkarnRenderElement>,
        executed: Executed,
    }

    impl World {
        fn new() -> World {
            World {
                ctx: BlurContext::new(),
                gpu: FakeGpu::default(),
                now: Instant::now(),
                spec: ListSpec {
                    scale: SCALE,
                    size: (1000, 800).into(),
                    color: OutputColorState::SDR,
                },
            }
        }

        /// A backdrop element for `owner` over `shape`; asks the context like a list builder does.
        fn backdrop(
            &mut self,
            owner: &Id,
            shape: &[Rectangle<i32, Physical>],
            params: BlurParams,
        ) -> SkarnRenderElement {
            self.ctx
                .element(request(owner, shape, params), None)
                .expect("the backdrop is admitted")
        }

        /// Builds a list with `build` (front to back) and runs both phases on it; `xray_start` is where the
        /// elements below every window begin (the end of the list when `None`).
        fn turn(
            &mut self,
            xray_start: Option<usize>,
            build: impl FnOnce(&mut World) -> Vec<SkarnRenderElement>,
        ) -> Turn {
            self.ctx.begin(self.spec);
            let list = build(self);
            let xray_start = xray_start.unwrap_or(list.len());
            self.ctx.track(&list, xray_start, CLEAR, self.now);
            let executed = self.ctx.execute(&mut self.gpu, &list, CLEAR, self.now);
            Turn { list, executed }
        }
    }

    fn backdrop_of<'a>(list: &'a [SkarnRenderElement], owner: &Id) -> &'a SkarnRenderElement {
        list.iter()
            .find(|element| matches!(element, SkarnRenderElement::Backdrop(b) if b.inner().owner() == owner))
            .expect("the backdrop is in the list")
    }

    /// The damage the backdrop of `owner` reports since `since`, relative to its geometry.
    fn damage_since(list: &[SkarnRenderElement], owner: &Id, since: CommitCounter) -> Vec<Rectangle<i32, Physical>> {
        backdrop_of(list, owner)
            .damage_since(SCALE, Some(since))
            .into_iter()
            .collect()
    }

    fn commit_of(list: &[SkarnRenderElement], owner: &Id) -> CommitCounter {
        backdrop_of(list, owner).current_commit()
    }

    fn window() -> Rectangle<i32, Physical> {
        rect(200, 200, 400, 300)
    }

    #[test]
    fn beneath_damage_becomes_backdrop_damage_grown_by_the_reach_and_clipped_to_the_shape() {
        for size in [4.0, 12.0, 24.0] {
            let mut world = World::new();
            let (owner, wall, video) = (Id::new(), Id::new(), Id::new());
            let plan = BlurPlan::new(size, 3, 1.0);
            let reach = plan.reach as i32;
            let scene = |world: &mut World, video_commit: usize| {
                let backdrop = world.backdrop(&owner, &[window()], params(size, false));
                vec![
                    backdrop,
                    solid(&video, rect(300, 250, 200, 100), video_commit),
                    solid(&wall, rect(0, 0, 1000, 800), 0),
                ]
            };
            let first = world.turn(None, |world| scene(world, 0));
            assert_eq!(first.executed.jobs, 1, "a new backdrop is a job");
            assert_eq!(world.ctx.stats().reasons, [Reason::New]);
            let region = plan.input_region(window(), rect(0, 0, 1000, 800)).unwrap();
            assert_eq!(
                world.gpu.calls.last(),
                Some(&Call::Chain {
                    levels: plan.levels,
                    valid: region.size
                })
            );
            let since = commit_of(&first.list, &owner);

            // Nothing changed: a cache hit, no job, no damage.
            let second = world.turn(None, |world| scene(world, 0));
            assert_eq!(second.executed.jobs, 0);
            assert_eq!(world.ctx.stats().cache_hits, 1);
            assert!(damage_since(&second.list, &owner, since).is_empty());

            // A 200 x 100 change beneath the window: that rectangle plus R on every side, clipped to the window.
            let third = world.turn(None, |world| scene(world, 1));
            assert_eq!(third.executed.jobs, 1);
            assert_eq!(world.ctx.stats().reasons.last(), Some(&Reason::Beneath));
            let expected = grow(rect(300, 250, 200, 100), reach).intersection(window()).unwrap();
            let relative = Rectangle::new(expected.loc - window().loc, expected.size);
            assert_eq!(
                damage_since(&third.list, &owner, since),
                [relative],
                "size {size}, reach {reach}"
            );
            assert_eq!(world.ctx.stats().jobs, 2);
        }
    }

    #[test]
    fn a_change_farther_than_the_reach_or_outside_the_region_costs_nothing() {
        let mut world = World::new();
        let (owner, wall, far) = (Id::new(), Id::new(), Id::new());
        let scene = |world: &mut World, commit: usize| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![
                backdrop,
                solid(&far, rect(800, 600, 100, 100), commit),
                solid(&wall, rect(0, 0, 1000, 800), 0),
            ]
        };
        world.turn(None, |world| scene(world, 0));
        let since = {
            let turn = world.turn(None, |world| scene(world, 0));
            commit_of(&turn.list, &owner)
        };
        let jobs = world.ctx.stats().jobs;
        let turn = world.turn(None, |world| scene(world, 1));
        assert_eq!(turn.executed.jobs, 0);
        assert_eq!(world.ctx.stats().jobs, jobs);
        assert!(damage_since(&turn.list, &owner, since).is_empty());
    }

    #[test]
    fn the_windows_own_damage_and_the_pointer_cost_no_job_and_damage_no_backdrop() {
        let mut world = World::new();
        let (owner, wall, text, pointer) = (Id::new(), Id::new(), Id::new(), Id::new());
        let scene = |world: &mut World, typed: usize, at: i32| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![
                // The pointer leads the list, the window's text is in front of its backdrop.
                solid(&pointer, rect(at, at / 2, 24, 24), 0),
                solid(&text, rect(220, 220, 80, 20), typed),
                backdrop,
                solid(&wall, rect(0, 0, 1000, 800), 0),
            ]
        };
        world.turn(None, |world| scene(world, 0, 0));
        let settled = world.turn(None, |world| scene(world, 0, 0));
        let since = commit_of(&settled.list, &owner);
        let jobs = world.ctx.stats().jobs;
        // Typing: the text repaints, nothing of the backdrop.
        let typed = world.turn(None, |world| scene(world, 1, 0));
        assert_eq!(world.ctx.stats().jobs, jobs);
        assert!(damage_since(&typed.list, &owner, since).is_empty());
        // The pointer crosses the window 100 times.
        for step in 0..100 {
            let moved = world.turn(None, |world| scene(world, 1, 100 + step * 8));
            assert_eq!(moved.executed.jobs, 0);
            assert!(damage_since(&moved.list, &owner, since).is_empty(), "step {step}");
        }
        assert_eq!(
            world.ctx.stats().jobs,
            jobs,
            "no job for anything in front of the backdrop"
        );
    }

    #[test]
    fn a_move_reblurs_and_damages_the_whole_shape_and_a_resize_allocates_per_bucket() {
        let mut world = World::new();
        let (owner, wall) = (Id::new(), Id::new());
        let scene = |world: &mut World, at: Rectangle<i32, Physical>| {
            let backdrop = world.backdrop(&owner, &[at], params(12.0, false));
            vec![backdrop, solid(&wall, rect(0, 0, 1000, 800), 0)]
        };
        let first = world.turn(None, |world| scene(world, rect(100, 100, 300, 200)));
        assert_eq!(world.gpu.allocations(), 1);
        let since = commit_of(&first.list, &owner);
        let moved = world.turn(None, |world| scene(world, rect(140, 120, 300, 200)));
        assert_eq!(moved.executed.jobs, 1);
        assert_eq!(world.ctx.stats().reasons.last(), Some(&Reason::Key));
        assert_eq!(damage_since(&moved.list, &owner, since), [rect(0, 0, 300, 200)]);
        assert_eq!(world.gpu.allocations(), 1, "a move keeps its images");
        // A resize inside the bucket: re-blurred, not reallocated.
        let since = commit_of(&moved.list, &owner);
        let grown = world.turn(None, |world| scene(world, rect(140, 120, 340, 220)));
        assert_eq!(grown.executed.jobs, 1);
        assert_eq!(world.gpu.allocations(), 1, "still the same bucket");
        assert_eq!(damage_since(&grown.list, &owner, since), [rect(0, 0, 340, 220)]);
        // Across it: new images, the old ones wait in the pool.
        let bigger = world.turn(None, |world| scene(world, rect(140, 120, 600, 500)));
        assert_eq!(bigger.executed.jobs, 1);
        assert_eq!(world.gpu.allocations(), 2);
        assert_eq!(world.ctx.pooled(), 1);
        // Back down: the old images come out of the pool.
        world.turn(None, |world| scene(world, rect(140, 120, 340, 220)));
        assert_eq!(world.gpu.allocations(), 2, "the pool served it");
        assert_eq!(world.ctx.stats().pool_hits, 1);
    }

    #[test]
    fn a_plan_change_reblurs_only_the_backdrop_it_concerns_and_a_look_change_none() {
        let mut world = World::new();
        let (a, b, wall) = (Id::new(), Id::new(), Id::new());
        let scene = |world: &mut World, size_a: f32, brightness_b: f32| {
            let first = world.backdrop(&a, &[rect(50, 50, 200, 200)], params(size_a, false));
            let mut look = params(12.0, false);
            look.brightness = brightness_b;
            let second = world.backdrop(&b, &[rect(500, 400, 200, 200)], look);
            vec![first, second, solid(&wall, rect(0, 0, 1000, 800), 0)]
        };
        let first = world.turn(None, |world| scene(world, 12.0, 0.8));
        assert_eq!(first.executed.jobs, 2);
        let (since_a, since_b) = (commit_of(&first.list, &a), commit_of(&first.list, &b));
        // A's size changes: its plan, its chain, its damage; B is untouched.
        let resized = world.turn(None, |world| scene(world, 40.0, 0.8));
        assert_eq!(resized.executed.jobs, 1);
        assert_eq!(damage_since(&resized.list, &a, since_a), [rect(0, 0, 200, 200)]);
        assert!(damage_since(&resized.list, &b, since_b).is_empty());
        // B's look changes: nothing is re-blurred, B's whole shape is damaged, A's nothing.
        let (since_a, since_b) = (commit_of(&resized.list, &a), commit_of(&resized.list, &b));
        let jobs = world.ctx.stats().jobs;
        let relooked = world.turn(None, |world| scene(world, 40.0, 1.0));
        assert_eq!(world.ctx.stats().jobs, jobs);
        assert_eq!(damage_since(&relooked.list, &b, since_b), [rect(0, 0, 200, 200)]);
        assert!(damage_since(&relooked.list, &a, since_a).is_empty());
    }

    #[test]
    fn disabling_the_blur_frees_the_images_and_the_backdrops() {
        let mut world = World::new();
        let (owner, wall) = (Id::new(), Id::new());
        world.turn(None, |world| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![backdrop, solid(&wall, rect(0, 0, 1000, 800), 0)]
        });
        assert!(world.ctx.allocated_bytes() > 0);
        assert_eq!(world.ctx.backdrops(), 1);
        world.ctx.release_all();
        assert_eq!(
            (world.ctx.allocated_bytes(), world.ctx.backdrops(), world.ctx.jobs()),
            (0, 0, 0)
        );
        // A list without backdrops gives back what a window that left had.
        let mut world = World::new();
        world.turn(None, |world| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![backdrop, solid(&wall, rect(0, 0, 1000, 800), 0)]
        });
        world.turn(None, |_| vec![solid(&wall, rect(0, 0, 1000, 800), 0)]);
        assert_eq!((world.ctx.backdrops(), world.ctx.jobs()), (0, 0));
        assert_eq!(world.ctx.pooled(), 1, "the images wait in the pool");
        // ... for IDLE_FREE, and then they go (at the next list).
        world.now += IDLE_FREE + Duration::from_millis(1);
        world.turn(None, |_| vec![solid(&wall, rect(0, 0, 1000, 800), 0)]);
        assert_eq!((world.ctx.pooled(), world.ctx.allocated_bytes()), (0, 0));
    }

    #[test]
    fn stacked_backdrops_run_the_lower_first_and_the_upper_sees_it() {
        let mut world = World::new();
        let (lower, upper, wall, video) = (Id::new(), Id::new(), Id::new(), Id::new());
        let scene = |world: &mut World, commit: usize| {
            let top = world.backdrop(&upper, &[rect(300, 250, 300, 200)], params(12.0, false));
            let bottom = world.backdrop(&lower, &[rect(200, 200, 300, 200)], params(12.0, false));
            vec![
                top,
                bottom,
                solid(&video, rect(256, 300, 20, 20), commit),
                solid(&wall, rect(0, 0, 1000, 800), 0),
            ]
        };
        let first = world.turn(None, |world| scene(world, 0));
        assert_eq!(first.executed.jobs, 2);
        let lower_id = backdrop_of(&first.list, &lower).id().clone();
        let paints: Vec<&Vec<Id>> = world
            .gpu
            .calls
            .iter()
            .filter_map(|call| match call {
                Call::Paint { beneath, .. } => Some(beneath),
                _ => None,
            })
            .collect();
        // The lower one is painted first, without a backdrop beneath it; the upper has the lower's element beneath it.
        assert!(!paints[0].contains(&lower_id));
        assert!(paints[1].contains(&lower_id));
        let (since_lower, since_upper) = (commit_of(&first.list, &lower), commit_of(&first.list, &upper));
        // A change under the lower one re-blurs both, in order, in one turn.
        let before = world.gpu.calls.len();
        let turn = world.turn(None, |world| scene(world, 1));
        assert_eq!(turn.executed.jobs, 2);
        let chains = world.gpu.calls[before..]
            .iter()
            .filter(|call| matches!(call, Call::Chain { .. }))
            .count();
        assert_eq!(chains, 2);
        assert!(!damage_since(&turn.list, &lower, since_lower).is_empty());
        // The video is farther from the upper one than its reach: only the lower's damage, which the
        // upper sees as a change of the element beneath it, gets there.
        assert!(
            !damage_since(&turn.list, &upper, since_upper).is_empty(),
            "the upper sees the lower change"
        );
    }

    #[test]
    fn xray_backdrops_of_one_plan_share_one_job_and_windows_do_not_touch_it() {
        let mut world = World::new();
        let (bar, dock, wall, window, below) = (Id::new(), Id::new(), Id::new(), Id::new(), Id::new());
        let scene = |world: &mut World, window_at: i32, wallpaper: usize| {
            let first = world.backdrop(&bar, &[rect(0, 0, 1000, 40)], params(24.0, true));
            let second = world.backdrop(&dock, &[rect(300, 740, 400, 60)], params(24.0, true));
            // The bars and a window first, then what is below every window.
            vec![
                first,
                second,
                solid(&window, rect(window_at, 300, 300, 200), 0),
                solid(&below, rect(0, 0, 1000, 800), wallpaper),
                solid(&wall, rect(0, 0, 1000, 800), 0),
            ]
        };
        let first = world.turn(Some(3), |world| scene(world, 100, 0));
        assert_eq!(world.ctx.jobs(), 1, "two xray backdrops, one slot");
        assert_eq!(first.executed.jobs, 1);
        let chains = world.gpu.chains();
        // A window moving under them: nothing.
        for at in [120, 160, 400] {
            let moved = world.turn(Some(3), |world| scene(world, at, 0));
            assert_eq!(moved.executed.jobs, 0);
        }
        assert_eq!(world.gpu.chains(), chains);
        // The wallpaper changing: one job for both.
        let (since_bar, since_dock) = (commit_of(&first.list, &bar), commit_of(&first.list, &dock));
        let changed = world.turn(Some(3), |world| scene(world, 400, 1));
        assert_eq!(changed.executed.jobs, 1);
        assert_eq!(world.gpu.chains(), chains + 1);
        assert!(!damage_since(&changed.list, &bar, since_bar).is_empty());
        assert!(!damage_since(&changed.list, &dock, since_dock).is_empty());
    }

    #[test]
    fn the_budget_runs_six_jobs_and_defers_the_rest_which_converge_next_turn() {
        let mut world = World::new();
        let wall = Id::new();
        let owners: Vec<Id> = (0..9).map(|_| Id::new()).collect();
        let scene = |world: &mut World| {
            let mut list: Vec<SkarnRenderElement> = owners
                .iter()
                .enumerate()
                .map(|(i, owner)| {
                    world.backdrop(owner, &[rect(10 + 105 * i as i32, 100, 100, 100)], params(12.0, false))
                })
                .collect();
            list.push(solid(&wall, rect(0, 0, 1000, 800), 0));
            list
        };
        let first = world.turn(None, |world| scene(world));
        assert_eq!((first.executed.jobs, first.executed.deferred), (6, 3));
        assert_eq!(world.ctx.stats().budget_deferred, 3);
        let second = world.turn(None, |world| scene(world));
        assert_eq!((second.executed.jobs, second.executed.deferred), (3, 0));
        let third = world.turn(None, |world| scene(world));
        assert_eq!(third.executed.jobs, 0);
        assert_eq!(world.ctx.stats().jobs, 9);
    }

    #[test]
    fn a_deferred_backdrop_is_damaged_again_until_its_job_runs() {
        let mut world = World::new();
        let wall = Id::new();
        let owners: Vec<Id> = (0..7).map(|_| Id::new()).collect();
        let scene = |world: &mut World| {
            let mut list: Vec<SkarnRenderElement> = owners
                .iter()
                .enumerate()
                .map(|(i, owner)| {
                    world.backdrop(owner, &[rect(10 + 105 * i as i32, 100, 100, 100)], params(12.0, false))
                })
                .collect();
            list.push(solid(&wall, rect(0, 0, 1000, 800), 0));
            list
        };
        let first = world.turn(None, |world| scene(world));
        assert_eq!((first.executed.jobs, first.executed.deferred), (6, 1));
        // Jobs run farthest back first, so the one left over is the nearest the front.
        let last = &owners[0];
        let since = commit_of(&first.list, last);
        let second = world.turn(None, |world| scene(world));
        assert_eq!(second.executed.jobs, 1);
        assert_eq!(damage_since(&second.list, last, since), [rect(0, 0, 100, 100)]);
    }

    #[test]
    fn limits_refuse_cleanly() {
        // 17 backdrops: the 17th is refused.
        let mut world = World::new();
        let owners: Vec<Id> = (0..17).map(|_| Id::new()).collect();
        world.ctx.begin(world.spec);
        let spec = world.spec;
        let admitted = owners
            .iter()
            .enumerate()
            .filter(|(i, owner)| {
                let shape = [rect(10 * *i as i32, 0, 8, 8)];
                world
                    .ctx
                    .element(request(owner, &shape, params(12.0, false)), None)
                    .is_some()
            })
            .count();
        assert_eq!(admitted, MAX_BACKDROPS);
        assert_eq!(world.ctx.stats().refused, 1);
        // The blurred area: five screens are more than four.
        world.ctx.begin(spec);
        let results: Vec<bool> = (0..5)
            .map(|_| {
                let shape = [rect(0, 0, 1000, 800)];
                world
                    .ctx
                    .element(request(&Id::new(), &shape, params(12.0, false)), None)
                    .is_some()
            })
            .collect();
        assert_eq!(results, [true, true, true, true, false]);
        // The byte cap: a region no output could have.
        let mut huge = World::new();
        huge.spec.size = (40000, 30000).into();
        huge.ctx.begin(huge.spec);
        let shape = [rect(0, 0, 40000, 30000)];
        assert!(huge
            .ctx
            .element(request(&Id::new(), &shape, params(12.0, false)), None)
            .is_none());
        assert_eq!(huge.ctx.stats().refused, 1);
        // A request that is off the output or empty is no backdrop either, and no refusal.
        let mut world = World::new();
        world.ctx.begin(world.spec);
        for shape in [vec![], vec![rect(2000, 0, 10, 10)]] {
            assert!(world
                .ctx
                .element(request(&Id::new(), &shape, params(12.0, false)), None)
                .is_none());
        }
        assert_eq!(world.ctx.stats().refused, 0);
    }

    #[test]
    fn a_change_of_the_output_colour_state_or_scale_reblurs_and_a_repeated_list_does_not() {
        use crate::color::{MasteringDisplay, SdrTransfer};

        let mut world = World::new();
        let (owner, wall) = (Id::new(), Id::new());
        let scene = |world: &mut World| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![backdrop, solid(&wall, rect(0, 0, 1000, 800), 0)]
        };
        let first = world.turn(None, |world| scene(world));
        assert_eq!(first.executed.jobs, 1);
        let quiet = world.turn(None, |world| scene(world));
        assert_eq!(quiet.executed.jobs, 0);
        // An HDR toggle (or a change of SDR white): the working state is another one.
        world.spec.color = OutputColorState::hdr(None::<MasteringDisplay>, None, None, 203.0, SdrTransfer::Gamma22);
        let since = commit_of(&quiet.list, &owner);
        let hdr = world.turn(None, |world| scene(world));
        assert_eq!(hdr.executed.jobs, 1);
        assert_eq!(world.ctx.stats().reasons.last(), Some(&Reason::Key));
        assert_eq!(damage_since(&hdr.list, &owner, since), [rect(0, 0, 400, 300)]);
        world.spec.color.sdr_white = 300.0;
        assert_eq!(
            world.turn(None, |world| scene(world)).executed.jobs,
            1,
            "so is another SDR white"
        );
        // A scale change: the plan (in physical pixels) and the region move.
        world.spec.scale = Scale::from(2.0);
        let scaled = world.turn(None, |world| scene(world));
        assert_eq!(scaled.executed.jobs, 1);
        assert_eq!(world.turn(None, |world| scene(world)).executed.jobs, 0);
    }

    /// Not an assertion (a debug build on a busy machine proves nothing): the CPU cost of `track` for four
    /// backdrops over fifty elements, printed for the report (the budget is 50 us, contract §9.1).
    #[test]
    fn track_cost_is_small() {
        let mut world = World::new();
        let owners: Vec<Id> = (0..4).map(|_| Id::new()).collect();
        let ids: Vec<Id> = (0..46).map(|_| Id::new()).collect();
        let wall = Id::new();
        let scene = |world: &mut World| {
            let mut list: Vec<SkarnRenderElement> = owners
                .iter()
                .enumerate()
                .map(|(i, owner)| {
                    world.backdrop(owner, &[rect(50 + 230 * i as i32, 100, 200, 300)], params(12.0, false))
                })
                .collect();
            list.extend(
                ids.iter()
                    .enumerate()
                    .map(|(i, id)| solid(id, rect(10 * i as i32, 500, 8, 8), 0)),
            );
            list.push(solid(&wall, rect(0, 0, 1000, 800), 0));
            list
        };
        world.turn(None, |world| scene(world));
        // The list is rebuilt every turn, which is not what is timed: `track` alone, on a settled list.
        world.ctx.begin(world.spec);
        let list = scene(&mut world);
        world.ctx.track(&list, list.len(), CLEAR, world.now);
        world.ctx.execute(&mut world.gpu, &list, CLEAR, world.now);
        let rounds = 200;
        let started = Instant::now();
        for _ in 0..rounds {
            world.ctx.track(&list, list.len(), CLEAR, world.now);
        }
        let per = started.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
        eprintln!("track over 4 backdrops and {} elements: {per:.1} us", list.len());
        assert_eq!(world.ctx.stats().jobs, 4, "nothing ran again");
    }

    #[test]
    fn a_failed_job_is_tried_again_from_scratch_and_a_generation_bump_redraws_everything() {
        let mut world = World::new();
        let (owner, wall) = (Id::new(), Id::new());
        let scene = |world: &mut World| {
            let backdrop = world.backdrop(&owner, &[window()], params(12.0, false));
            vec![backdrop, solid(&wall, rect(0, 0, 1000, 800), 0)]
        };
        world.gpu.fail_chain = true;
        let failed = world.turn(None, |world| scene(world));
        assert_eq!((failed.executed.jobs, failed.executed.failed), (0, 1));
        assert!(
            backdrop_of(&failed.list, &owner).opaque_regions(SCALE).is_empty(),
            "no picture: nothing is hidden"
        );
        world.gpu.fail_chain = false;
        let again = world.turn(None, |world| scene(world));
        assert_eq!(again.executed.jobs, 1);
        assert!(!backdrop_of(&again.list, &owner).opaque_regions(SCALE).is_empty());
        let quiet = world.turn(None, |world| scene(world));
        assert_eq!(quiet.executed.jobs, 0);
        // The session was resumed: the images may be gone.
        let since = commit_of(&quiet.list, &owner);
        world.ctx.invalidate();
        assert_eq!(world.ctx.allocated_bytes(), 0);
        let resumed = world.turn(None, |world| scene(world));
        assert_eq!(resumed.executed.jobs, 1);
        assert_eq!(damage_since(&resumed.list, &owner, since), [rect(0, 0, 400, 300)]);
        assert_eq!(world.ctx.generation(), 2);
    }

    #[test]
    fn a_backdrop_hides_what_is_beneath_only_once_its_picture_exists() {
        let mut world = World::new();
        let (owner, wall) = (Id::new(), Id::new());
        // Six backdrops are ahead of it in the budget: its first job is deferred.
        let others: Vec<Id> = (0..6).map(|_| Id::new()).collect();
        let turn = world.turn(None, |world| {
            let mut list: Vec<SkarnRenderElement> = others
                .iter()
                .enumerate()
                .map(|(i, other)| world.backdrop(other, &[rect(10 + 60 * i as i32, 700, 50, 50)], params(12.0, false)))
                .collect();
            list.insert(0, world.backdrop(&owner, &[window()], params(12.0, false)));
            list.push(solid(&wall, rect(0, 0, 1000, 800), 0));
            list
        });
        assert_eq!(turn.executed.deferred, 1);
        assert!(
            backdrop_of(&turn.list, &owner).opaque_regions(SCALE).is_empty(),
            "no picture yet: what is beneath shows"
        );
        assert!(!backdrop_of(&turn.list, &others[0]).opaque_regions(SCALE).is_empty());
    }

    /// One backdrop over a wall whose lower-left `video` square has commit `video_commit`.
    fn one_window(world: &mut World, owner: &Id, wall: &Id, video: &Id, video_commit: usize) -> Turn {
        world.turn(None, |world| {
            vec![
                world.backdrop(owner, &[window()], params(12.0, false)),
                solid(video, rect(300, 250, 200, 100), video_commit),
                solid(wall, rect(0, 0, 1000, 800), 0),
            ]
        })
    }

    #[test]
    fn the_counters_equal_what_the_fake_gpu_was_asked() {
        let mut world = World::new();
        let (owner, wall, video) = (Id::new(), Id::new(), Id::new());
        one_window(&mut world, &owner, &wall, &video, 0);
        one_window(&mut world, &owner, &wall, &video, 0);
        one_window(&mut world, &owner, &wall, &video, 1);
        one_window(&mut world, &owner, &wall, &video, 2);
        let stats = world.ctx.snapshot();
        assert_eq!(stats.jobs as usize, world.gpu.chains());
        assert_eq!(stats.jobs, 3);
        assert_eq!(stats.pool_misses as usize, world.gpu.allocations());
        assert_eq!(stats.pool_misses, 1);
        assert_eq!(stats.cache_hits, 1);
        let paints = world.gpu.calls.iter().filter(|call| matches!(call, Call::Paint { .. })).count();
        assert_eq!(paints as u64, stats.jobs);
        let plan = BlurPlan::new(12.0, 3, 1.0);
        let region = plan.input_region(window(), rect(0, 0, 1000, 800)).unwrap();
        assert_eq!(stats.job_pixels, 3 * area(region.size) as u64);
        assert_eq!(stats.reasons, ["new", "beneath", "beneath"]);
        assert_eq!(stats.backdrops, 1);
        assert_eq!(stats.allocated_bytes, world.ctx.allocated_bytes());
        assert_eq!((stats.refusals, stats.failures, stats.budget_deferred), (0, 0, 0));
        assert_eq!(stats.generation, 1);
    }

    #[test]
    fn the_snapshot_describes_each_backdrop_and_a_reset_zeroes_only_the_counters() {
        let mut world = World::new();
        let (owner, wall, video) = (Id::new(), Id::new(), Id::new());
        one_window(&mut world, &owner, &wall, &video, 0);
        let plan = BlurPlan::new(12.0, 3, 1.0);
        let stats = world.ctx.snapshot();
        assert_eq!(stats.list.len(), 1);
        let info = &stats.list[0];
        assert_eq!(info.shape, [window().into()]);
        assert_eq!((info.levels, info.offset, info.reach), (plan.levels, plan.offset, plan.reach));
        assert_eq!((info.xray, info.alpha, info.state, info.reason), (false, 1.0, "current", Some("new")));
        assert_eq!(stats.planned_jobs, 1);

        world.ctx.reset_stats();
        let after = world.ctx.snapshot();
        assert_eq!((after.jobs, after.job_pixels, after.pool_misses, after.cache_hits), (0, 0, 0, 0));
        assert!(after.reasons.is_empty());
        assert_eq!((after.backdrops, after.list.len()), (1, 1), "what is live stays");
        assert!(after.allocated_bytes > 0);
    }

    #[test]
    fn timing_off_never_asks_the_gpu_and_timing_on_reports_what_it_says() {
        let mut world = World::new();
        world.ctx.set_timing(false);
        let (owner, wall, video) = (Id::new(), Id::new(), Id::new());
        world.gpu.timings = vec![123];
        one_window(&mut world, &owner, &wall, &video, 0);
        one_window(&mut world, &owner, &wall, &video, 1);
        assert_eq!(world.gpu.timing_asks, 0, "no readback while timing is off");
        assert_eq!(world.ctx.gpu_time(), GpuTime::default());

        world.ctx.set_timing(true);
        world.gpu.timings = vec![90_000, 40_000];
        one_window(&mut world, &owner, &wall, &video, 2);
        assert_eq!(world.gpu.timing_asks, 1);
        let gpu = world.ctx.snapshot().gpu;
        assert_eq!((gpu.chains, gpu.total_ns, gpu.last_ns, gpu.max_ns), (2, 130_000, 40_000, 90_000));
        world.ctx.reset_stats();
        assert_eq!(world.ctx.gpu_time(), GpuTime::default());
    }
}
