//! The plan of a dual-Kawase blur: how many levels, at which offset, and how far it reaches.
//!
//! The plan is a pure function of the requested radius, the pass ceiling and the output scale, so
//! the CPU reference ([`super::reference`]), the GPU chain (EFX.6) and the damage expansion of the
//! tracker (EFX.8) all read one set of numbers. `docs/design/effects/00-contract.md` §4.3 is the
//! design; this file is its arithmetic.
//!
//! # The chain
//!
//! `S` is the scene beneath a blurred region, at physical resolution (level 0). `levels = P` down
//! passes build levels `1 ..= P`, each half the size of the one before (`ceil(n / 2)`); `P - 1` up
//! passes go from level `P` back up to level 1, which is **kept: it is `B`**, half the resolution
//! of `S`. The composite samples `B` bilinearly. With `o` the plan's [`offset`](BlurPlan::offset):
//!
//! * a **down** pass into level `i` writes texel `(x, y)` from the block centre `c = (2x + 1,
//!   2y + 1)` in texel coordinates of level `i - 1` (a texel `k` spans `[k, k + 1)`), as
//!   `(4 T(c) + sum T(c + (+-o, +-o))) / 8`: five bilinear taps, `o` in texels of the *input*;
//! * an **up** pass into level `i - 1` writes texel `(x, y)` from `c = ((x + 0.5) / 2, (y + 0.5) /
//!   2)` in texel coordinates of level `i`, as `(sum T(c +- (o, 0)) + sum T(c +- (0, o)) + 2 sum
//!   T(c + (+-o/2, +-o/2))) / 12`: eight bilinear taps, `o` in texels of the *input* again.
//!
//! Every tap is clamped to the level's valid rectangle (the sampler's clamp-to-edge), so the
//! outside of the region repeats its edge texel.

use smithay::utils::{Physical, Rectangle};

/// The most levels (down passes) a plan has: `passes` in the configuration is at most 6.
pub const MAX_LEVELS: u32 = 6;
/// The smallest offset of a pass, in texels of its input. Below it the five taps of a down pass
/// fall inside one bilinear footprint and the blur stops being one.
pub const MIN_OFFSET: f32 = 0.5;
/// The largest offset of a pass. Beyond it the taps of neighbouring blocks no longer overlap and
/// the result breaks up into a pattern instead of a blur (a `size` the passes cannot reach
/// saturates here).
pub const MAX_OFFSET: f32 = 4.0;

/// The kernel radius of a chain of `levels` passes at `offset`, in physical pixels:
/// `(o + 0.5) * (3 * 2^P - 5) + 1`, the design's `R(P, o)` (§4.3).
///
/// One down pass into level `i` reads `o + 0.5` texels of level `i - 1` away from its block
/// centre, which is `2^(i-1) (o + 0.5)` pixels; one up pass out of level `i` reads `o + 0.5`
/// texels of level `i`, which is `2^i (o + 0.5)` pixels; the sum over `i = 1 ..= P` of the first
/// and `i = 2 ..= P` of the second is `(o + 0.5)(2^P - 1 + 2^(P+1) - 4) = (o + 0.5)(3 * 2^P - 5)`;
/// the composite's bilinear tap on `B` adds one pixel. This is a radius measured from the
/// *centre* of the coarsest block: [`BlurPlan::new`] inverts it to choose the offset (so `size` is
/// this radius), but it is **not** the support, see [`support_for`].
pub fn reach_for(levels: u32, offset: f32) -> f32 {
    (offset + 0.5) * (3.0 * (1u32 << levels) as f32 - 5.0) + 1.0
}

/// The support radius of the chain in physical pixels: no pixel of the composite depends on a
/// source pixel farther (in either axis) than this, at any alignment of the pixel against the
/// blocks, which is what every damage expansion needs.
///
/// The design's `R(P, o)` ([`reach_for`]) measures from the centre of the coarsest block and as a
/// continuous radius, but the support is made of whole texels, and a bilinear tap reads a second
/// texel only where its fraction is not zero; `reference.rs` measures up to 31 pixels more than
/// `R` at `P = 6` (the design foresaw "block alignment can add a pixel"; it adds up to half a
/// coarsest block), and the excess is not a constant, it steps with `o`. So the support is computed
/// exactly, by following the extent of the affected texels through the passes: a perturbed pixel
/// at each alignment against the `2^P` blocks, then each down pass, each up pass and the composite
/// keep the range of output texels one of whose taps reads an affected texel with a non-zero
/// weight. The ends of that range are exact (every pass is monotone), and the result equals what
/// the reference measures by perturbing one pixel, which its tests check on a fine grid of
/// offsets. At `o = 0.5` the taps fall on texel centres, the outermost weights are zero and the
/// result is `R` itself.
pub fn support_for(levels: u32, offset: f32) -> u32 {
    /// A bilinear tap's second texel counts when its weight is above this.
    const EPS: f64 = 1e-6;
    /// Whether a tap at `u` (texel coordinates, centres at `k + 0.5`) reads a texel of `lo ..= hi`.
    fn reads(u: f64, lo: i64, hi: i64) -> bool {
        let f = u - 0.5;
        let t0 = f.floor();
        let t1 = if f - t0 > EPS { t0 + 1.0 } else { t0 };
        t0 as i64 <= hi && t1 as i64 >= lo
    }
    /// The range of texels `x` in `from ..= to` one of whose taps, at `centre(x) + d` for a `d`
    /// of `deltas`, reads the range `lo ..= hi`.
    fn affected(
        (lo, hi): (i64, i64),
        (from, to): (i64, i64),
        centre: impl Fn(i64) -> f64,
        deltas: &[f64],
    ) -> (i64, i64) {
        let mut range: Option<(i64, i64)> = None;
        for x in from..=to {
            if deltas.iter().any(|d| reads(centre(x) + d, lo, hi)) {
                range = Some(range.map_or((x, x), |(a, _)| (a, x)));
            }
        }
        range.expect("a texel is always read by the texel above it")
    }

    let o = f64::from(offset);
    let levels = levels.clamp(1, MAX_LEVELS);
    let block = 1i64 << levels;
    let slack = o.ceil() as i64 + 4;
    let mut far = 0;
    for r in 0..block {
        let p = 1000 * block + r;
        let mut range = (p, p);
        for _ in 0..levels {
            // Down: x reads c = 2x + 1 and c +- o.
            let window = ((range.0 - slack) / 2 - 1, (range.1 + slack) / 2 + 1);
            range = affected(range, window, |x| (2 * x + 1) as f64, &[0.0, o, -o]);
        }
        for _ in 1..levels {
            // Up: x reads c = (x + 0.5) / 2 at c +- o, c and c +- o / 2.
            let window = (2 * range.0 - 2 * slack, 2 * range.1 + 2 * slack);
            range = affected(
                range,
                window,
                |x| (x as f64 + 0.5) / 2.0,
                &[0.0, o, -o, o / 2.0, -o / 2.0],
            );
        }
        // The composite samples level 1 at (X + 0.5) / 2.
        let window = (2 * range.0 - 4, 2 * range.1 + 4);
        range = affected(range, window, |x| (x as f64 + 0.5) / 2.0, &[0.0]);
        far = far.max(p - range.0).max(range.1 - p);
    }
    far as u32
}

/// [`support_for`], computed once per `(levels, offset)` on each thread. It walks every texel the
/// chain touches at each of the `2^levels` alignments, which at 6 levels and the largest offsets
/// is ~10 ms: a plan is made for every backdrop of every frame ([`BlurPlan::new`]), and with
/// `[panel.effects.bar] blur_size = 128` at scale 1.5 that cost every display frame its vblank.
/// The keys are the blurs the configuration and the clients ask for, a handful; the table is
/// emptied should a client's requests make it grow past [`SUPPORT_CACHE_MAX`].
fn cached_support(levels: u32, offset: f32) -> u32 {
    thread_local! {
        static SUPPORT: std::cell::RefCell<std::collections::HashMap<(u32, u32), u32>> =
            std::cell::RefCell::new(std::collections::HashMap::new());
    }
    SUPPORT.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(reach) = cache.get(&(levels, offset.to_bits())) {
            return *reach;
        }
        if cache.len() >= SUPPORT_CACHE_MAX {
            cache.clear();
        }
        let reach = support_for(levels, offset);
        cache.insert((levels, offset.to_bits()), reach);
        reach
    })
}

/// The most `(levels, offset)` pairs [`cached_support`] keeps.
const SUPPORT_CACHE_MAX: usize = 64;

/// The kind of one pass of the chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassKind {
    /// The 5-tap downsample into the next level.
    Down,
    /// The 8-tap upsample into the previous level.
    Up,
}

/// One pass of the chain, in execution order: reads level `from`, writes level `to`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pass {
    pub kind: PassKind,
    pub from: u32,
    pub to: u32,
    /// Offset in texels of the input level.
    pub offset: f32,
}

/// The plan of one blurred region: `levels`, `offset`, `reach` and the radius asked for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurPlan {
    /// Down passes (and so the deepest level), `1 ..= MAX_LEVELS`; `2 * levels - 1` passes in all.
    pub levels: u32,
    /// Offset of every pass, texels of the pass's input, `MIN_OFFSET ..= MAX_OFFSET`.
    pub offset: f32,
    /// Support radius in physical pixels, [`support_for`]: no composite pixel
    /// depends on a source pixel farther away. Every damage expansion adds this.
    pub reach: u32,
    /// The radius asked for, physical pixels (`size_logical * scale`).
    pub target: f32,
}

impl BlurPlan {
    /// The plan for a blur of radius `size_logical` (logical pixels, independent of the scale) on
    /// an output of `scale`, with at most `passes_max` levels. The radius is the design's kernel
    /// radius [`reach_for`]; the plan's `reach` is the support, a few pixels more
    /// ([`support_for`]).
    ///
    /// `levels` is the largest `p <= passes_max` whose gentlest blur (`o = 0.5`) still fits inside
    /// the target, and at least 1: `passes` is a ceiling, so a light blur is cheap by itself.
    /// `offset` then stretches that chain to the target, `(target - 1) / (3 * 2^levels - 5) - 0.5`,
    /// clamped to `MIN_OFFSET ..= MAX_OFFSET`. A radius the ceiling cannot reach saturates at the
    /// largest offset (`--check-config` says so). A non-finite or negative size is taken as 0.
    pub fn new(size_logical: f32, passes_max: u32, scale: f64) -> BlurPlan {
        let size = if size_logical.is_finite() {
            f64::from(size_logical).max(0.0)
        } else {
            0.0
        };
        let scale = if scale.is_finite() { scale.max(0.0) } else { 1.0 };
        let target = size * scale;
        let passes_max = passes_max.clamp(1, MAX_LEVELS);
        let mut levels = 1;
        for p in 2..=passes_max {
            if f64::from(reach_for(p, MIN_OFFSET)) <= target {
                levels = p;
            }
        }
        let span = f64::from(3 * (1u32 << levels) - 5);
        let offset = ((target - 1.0) / span - 0.5).clamp(f64::from(MIN_OFFSET), f64::from(MAX_OFFSET)) as f32;
        let reach = cached_support(levels, offset);
        BlurPlan {
            levels,
            offset,
            reach,
            target: target as f32,
        }
    }

    /// Whether the blur falls short of its target radius because the offset saturated.
    pub fn saturated(&self) -> bool {
        self.offset >= MAX_OFFSET && reach_for(self.levels, self.offset) < self.target
    }

    /// The passes in execution order: `levels` downs into levels `1 ..= levels`, then
    /// `levels - 1` ups from level `levels` to level 1, which is `B`.
    pub fn passes(&self) -> Vec<Pass> {
        let down = (1..=self.levels).map(|i| Pass {
            kind: PassKind::Down,
            from: i - 1,
            to: i,
            offset: self.offset,
        });
        let up = (1..self.levels).rev().map(|i| Pass {
            kind: PassKind::Up,
            from: i + 1,
            to: i,
            offset: self.offset,
        });
        down.chain(up).collect()
    }

    /// The valid size of `level` for an input region of `size` texels at level 0: `ceil(n / 2^level)`.
    /// The shaders clamp every tap to this rectangle.
    pub fn level_size(size: (u32, u32), level: u32) -> (u32, u32) {
        (size.0.div_ceil(1 << level), size.1.div_ceil(1 << level))
    }

    /// The allocated size of the input region `size`: rounded up to a multiple of `2^levels`, so
    /// every level is allocated at an exact division of it.
    pub fn allocation_size(&self, size: (u32, u32)) -> (u32, u32) {
        let m = 1u32 << self.levels;
        (size.0.div_ceil(m) * m, size.1.div_ceil(m) * m)
    }

    /// The input region `Rs` of a blurred `region`: grown by `reach` on every side and clipped to
    /// `output` (both physical, in element space). `None` when nothing of it is on the output.
    pub fn input_region(
        &self,
        region: Rectangle<i32, Physical>,
        output: Rectangle<i32, Physical>,
    ) -> Option<Rectangle<i32, Physical>> {
        let reach = self.reach as i32;
        let grown = Rectangle::new(
            (region.loc.x - reach, region.loc.y - reach).into(),
            (region.size.w + 2 * reach, region.size.h + 2 * reach).into(),
        );
        let clipped = grown.intersection(output)?;
        (!clipped.is_empty()).then_some(clipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn plans_are_cheap_after_the_first() {
        let first = BlurPlan::new(128.0, 6, 1.5);
        assert_eq!(first.reach, support_for(first.levels, first.offset));
        let started = std::time::Instant::now();
        for _ in 0..100 {
            assert_eq!(BlurPlan::new(128.0, 6, 1.5), first);
        }
        // 100 uncached plans of this size take about a second.
        assert!(started.elapsed() < std::time::Duration::from_millis(50), "{:?}", started.elapsed());
    }

    /// The three worked plans of the design (§4.3) at the user's scale of 1.5.
    #[test]
    fn worked_plans() {
        // The design's 18, 36 and 72 are the kernel radius (`reach_for`), which the offset hits
        // exactly; `reach` is the support the reference measures (`support_for`), 20, 39 and 73.
        let p = BlurPlan::new(12.0, 3, 1.5);
        assert_eq!((p.levels, p.reach), (2, 20));
        assert!((reach_for(p.levels, p.offset) - 18.0).abs() < 1e-3);
        assert!((p.offset - 1.93).abs() < 0.005, "{}", p.offset);
        assert_eq!(p.target, 18.0);

        let p = BlurPlan::new(24.0, 3, 1.5);
        assert_eq!((p.levels, p.reach), (3, 39));
        assert!((reach_for(p.levels, p.offset) - 36.0).abs() < 1e-3);
        assert!((p.offset - 1.34).abs() < 0.005, "{}", p.offset);

        let p = BlurPlan::new(48.0, 4, 1.5);
        assert_eq!((p.levels, p.reach), (4, 73));
        assert!((reach_for(p.levels, p.offset) - 72.0).abs() < 1e-3);
        assert!((p.offset - 1.15).abs() < 0.005, "{}", p.offset);
    }

    #[test]
    fn reach_formula_values() {
        // P = 1: o + 1.5; P = 2: 7 (o + 0.5) + 1; P = 3: 19 (o + 0.5) + 1.
        assert!((reach_for(1, 2.0) - 3.5).abs() < 1e-6);
        assert!((reach_for(2, 1.0) - 11.5).abs() < 1e-6);
        assert!((reach_for(3, 0.5) - 20.0).abs() < 1e-6);
        assert!((reach_for(6, 4.0) - (4.5 * 187.0 + 1.0)).abs() < 1e-3);
        // The support is the same at o = 0.5 (taps on texel centres) and more elsewhere.
        assert_eq!(support_for(1, 0.5), 2);
        assert_eq!(support_for(2, 0.5), 8);
        assert_eq!(support_for(3, 0.5), 20);
        assert_eq!(support_for(2, 1.0), 13);
        assert_eq!(support_for(6, 4.0), 874);
    }

    #[test]
    fn passes_are_a_ceiling() {
        // A light blur is cheap by itself even when many passes are allowed.
        assert_eq!(BlurPlan::new(3.0, 6, 1.0).levels, 1);
        assert_eq!(BlurPlan::new(12.0, 6, 1.5).levels, 2);
        // And the ceiling holds however large the radius.
        assert_eq!(BlurPlan::new(128.0, 2, 2.0).levels, 2);
        assert_eq!(BlurPlan::new(128.0, 99, 2.0).levels, 6);
        // At least one level, whatever is asked.
        assert_eq!(BlurPlan::new(0.0, 0, 1.0).levels, 1);
        assert_eq!(BlurPlan::new(f32::NAN, 3, f64::NAN).levels, 1);
    }

    #[test]
    fn offset_is_clamped_and_saturation_is_flagged() {
        let p = BlurPlan::new(200.0, 3, 1.0);
        assert_eq!(p.offset, MAX_OFFSET);
        assert!(p.saturated());
        assert!(reach_for(p.levels, p.offset) < 200.0);
        let tiny = BlurPlan::new(1.0, 4, 1.0);
        assert_eq!(tiny.offset, MIN_OFFSET);
        assert!(!BlurPlan::new(12.0, 3, 1.5).saturated());
        for size in [1.0, 2.0, 6.0, 12.0, 24.0, 48.0, 100.0, 128.0] {
            for passes in 1..=6 {
                for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
                    let p = BlurPlan::new(size, passes, scale);
                    assert!((1..=passes).contains(&p.levels));
                    assert!((MIN_OFFSET..=MAX_OFFSET).contains(&p.offset));
                    // Unless saturated (or at the floor), the chain lands on the target.
                    if p.offset > MIN_OFFSET && p.offset < MAX_OFFSET {
                        assert!((reach_for(p.levels, p.offset) - p.target).abs() < 1e-2, "{p:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn pass_list() {
        let p = BlurPlan::new(24.0, 3, 1.5);
        let passes = p.passes();
        assert_eq!(passes.len(), 2 * p.levels as usize - 1);
        let shape: Vec<_> = passes.iter().map(|q| (q.kind, q.from, q.to)).collect();
        assert_eq!(
            shape,
            [
                (PassKind::Down, 0, 1),
                (PassKind::Down, 1, 2),
                (PassKind::Down, 2, 3),
                (PassKind::Up, 3, 2),
                (PassKind::Up, 2, 1),
            ]
        );
        assert!(passes.iter().all(|q| q.offset == p.offset));
        let one = BlurPlan::new(1.0, 1, 1.0).passes();
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].kind, PassKind::Down);
    }

    #[test]
    fn level_and_allocation_sizes() {
        assert_eq!(BlurPlan::level_size((100, 37), 0), (100, 37));
        assert_eq!(BlurPlan::level_size((100, 37), 1), (50, 19));
        assert_eq!(BlurPlan::level_size((100, 37), 3), (13, 5));
        // ceil(ceil(n / 2) / 2) == ceil(n / 4): the levels are consistent with one another.
        for n in 1..200u32 {
            let half = BlurPlan::level_size((n, n), 1).0;
            assert_eq!(
                BlurPlan::level_size((half, half), 1).0,
                BlurPlan::level_size((n, n), 2).0
            );
        }
        let p = BlurPlan::new(24.0, 3, 1.5);
        assert_eq!(p.allocation_size((100, 37)), (104, 40));
        assert_eq!(p.allocation_size((64, 8)), (64, 8));
    }

    #[test]
    fn input_region_is_grown_then_clipped() {
        let p = BlurPlan::new(12.0, 3, 1.5); // reach 20
        let out = rect(0, 0, 3840, 2160);
        // Inside: grown by the reach on every side.
        assert_eq!(p.input_region(rect(100, 100, 50, 50), out), Some(rect(80, 80, 90, 90)));
        // Touching the top-left corner: clipped on two sides.
        assert_eq!(p.input_region(rect(0, 0, 50, 50), out), Some(rect(0, 0, 70, 70)));
        // A bar along the top edge.
        assert_eq!(p.input_region(rect(0, 0, 3840, 69), out), Some(rect(0, 0, 3840, 89)));
        // The bottom-right corner.
        assert_eq!(
            p.input_region(rect(3790, 2110, 50, 50), out),
            Some(rect(3770, 2090, 70, 70))
        );
        // Off the output, even with the margin: nothing.
        assert_eq!(p.input_region(rect(5000, 0, 10, 10), out), None);
        // Just inside the margin of the output still has an input region (its margin is on screen).
        assert!(p.input_region(rect(3840 + 10, 0, 10, 10), out).is_some());
    }
}
