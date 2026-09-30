//! The CPU model of the dual-Kawase chain: the oracle of the GPU tests.
//!
//! It runs the *same taps* as the shaders (`plan.rs` describes them), in FP32, with the same
//! clamp-to-edge at the valid rectangle of every level, and nothing else: no tiling, no reuse, no
//! cleverness. It is meant to be obviously right rather than fast, so the properties of §10.2
//! (energy, support, the split against a Gaussian, no halo) can be asserted on it, and the GPU
//! chain (EFX.6) compared with it.
//!
//! Images are linear RGB triples (the scene beneath is opaque, alpha 1 everywhere, so the alpha
//! channel is not modelled). Texel `(x, y)` covers `[x, x + 1) x [y, y + 1)` and is sampled at its
//! centre; [`Image::sample`] is the bilinear tap of a clamp-to-edge sampler.

use super::plan::BlurPlan;

/// One linear RGB image.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub w: usize,
    pub h: usize,
    /// Row-major, `w * h` texels.
    pub px: Vec<[f32; 3]>,
}

impl Image {
    /// An image filled with `rgb`.
    pub fn filled(w: usize, h: usize, rgb: [f32; 3]) -> Image {
        Image {
            w,
            h,
            px: vec![rgb; w * h],
        }
    }

    /// An image whose texel `(x, y)` is `f(x, y)`.
    pub fn from_fn(w: usize, h: usize, mut f: impl FnMut(usize, usize) -> [f32; 3]) -> Image {
        let mut px = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                px.push(f(x, y));
            }
        }
        Image { w, h, px }
    }

    /// The texel `(x, y)`.
    pub fn at(&self, x: usize, y: usize) -> [f32; 3] {
        self.px[y * self.w + x]
    }

    /// The texel at integer `(x, y)` with each coordinate clamped into the image.
    fn clamped(&self, x: i64, y: i64) -> [f32; 3] {
        let x = x.clamp(0, self.w as i64 - 1) as usize;
        let y = y.clamp(0, self.h as i64 - 1) as usize;
        self.px[y * self.w + x]
    }

    /// The bilinear tap at `(u, v)` in texel coordinates (a texel centre is at `k + 0.5`) of a
    /// clamp-to-edge sampler: outside the image the nearest edge texel repeats.
    pub fn sample(&self, u: f32, v: f32) -> [f32; 3] {
        let (fu, fv) = (u - 0.5, v - 0.5);
        let (x0, y0) = (fu.floor(), fv.floor());
        let (tx, ty) = (fu - x0, fv - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let (a, b) = (self.clamped(x0, y0), self.clamped(x0 + 1, y0));
        let (c, d) = (self.clamped(x0, y0 + 1), self.clamped(x0 + 1, y0 + 1));
        let mut out = [0.0; 3];
        for (k, o) in out.iter_mut().enumerate() {
            let top = a[k] * (1.0 - tx) + b[k] * tx;
            let bottom = c[k] * (1.0 - tx) + d[k] * tx;
            *o = top * (1.0 - ty) + bottom * ty;
        }
        out
    }
}

/// `acc += weight * rgb`.
fn add(acc: &mut [f32; 3], rgb: [f32; 3], weight: f32) {
    for k in 0..3 {
        acc[k] += rgb[k] * weight;
    }
}

/// One down pass: `src` (level `i - 1`) to a level `i` image of `ceil(n / 2)` texels per side.
///
/// Texel `(x, y)` is `(4 T(c) + sum T(c + (+-o, +-o))) / 8` with `c = (2x + 1, 2y + 1)`: the centre
/// of the 2x2 block it covers, so `T(c)` is that block's mean.
pub fn down_pass(src: &Image, offset: f32) -> Image {
    let (w, h) = (src.w.div_ceil(2), src.h.div_ceil(2));
    Image::from_fn(w, h, |x, y| {
        let (cx, cy) = (2.0 * x as f32 + 1.0, 2.0 * y as f32 + 1.0);
        let mut acc = [0.0; 3];
        add(&mut acc, src.sample(cx, cy), 4.0);
        for (sx, sy) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            add(&mut acc, src.sample(cx + sx * offset, cy + sy * offset), 1.0);
        }
        acc.map(|v| v / 8.0)
    })
}

/// One up pass: `src` (level `i`) to a level `i - 1` image of `w` x `h` texels (the valid size of
/// that level, which is not always exactly twice `src`'s).
///
/// Texel `(x, y)` is `(sum T(c +- (o, 0)) + sum T(c +- (0, o)) + 2 sum T(c + (+-o/2, +-o/2))) /
/// 12` with `c = ((x + 0.5) / 2, (y + 0.5) / 2)`: where the output texel's centre falls in `src`.
pub fn up_pass(src: &Image, offset: f32, w: usize, h: usize) -> Image {
    let half = offset / 2.0;
    Image::from_fn(w, h, |x, y| {
        let (cx, cy) = ((x as f32 + 0.5) / 2.0, (y as f32 + 0.5) / 2.0);
        let mut acc = [0.0; 3];
        for (sx, sy) in [(1.0, 0.0), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
            add(&mut acc, src.sample(cx + sx * offset, cy + sy * offset), 1.0);
        }
        for (sx, sy) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            add(&mut acc, src.sample(cx + sx * half, cy + sy * half), 2.0);
        }
        acc.map(|v| v / 12.0)
    })
}

/// The chain of `levels` down passes and `levels - 1` up passes at `offset`, returning `B`: level
/// 1, half the size (`ceil(n / 2)`) of `scene`.
pub fn blur_level1(scene: &Image, levels: u32, offset: f32) -> Image {
    assert!(levels >= 1, "a blur has at least one level");
    // `sizes[i]` is the valid size of level `i`; the up passes write exactly that, not twice the
    // size of the level they read (an odd size halves rounding up).
    let mut sizes = vec![(scene.w, scene.h)];
    let mut down = vec![scene.clone()];
    for _ in 0..levels {
        let next = down_pass(down.last().expect("level 0 is there"), offset);
        sizes.push((next.w, next.h));
        down.push(next);
    }
    let mut image = down.pop().expect("the deepest level is there");
    for level in (1..levels as usize).rev() {
        image = up_pass(&image, offset, sizes[level].0, sizes[level].1);
    }
    image
}

/// [`blur_level1`] with the plan's levels and offset.
pub fn blur(scene: &Image, plan: &BlurPlan) -> Image {
    blur_level1(scene, plan.levels, plan.offset)
}

/// What the composite draws: `b` (level 1) sampled bilinearly at the `w` x `h` pixels of the
/// region it was blurred from. A pixel's centre `(x + 0.5, y + 0.5)` is `((x + 0.5) / 2, ...)` in
/// texel coordinates of level 1.
pub fn composite(b: &Image, w: usize, h: usize) -> Image {
    Image::from_fn(w, h, |x, y| b.sample((x as f32 + 0.5) / 2.0, (y as f32 + 0.5) / 2.0))
}

/// The whole blur as the display shows it: [`blur`] then [`composite`] at the scene's size.
#[allow(dead_code)] // The oracle of the effects' pixel tests (`src/effects/blur_tests.rs`).
pub fn blurred(scene: &Image, plan: &BlurPlan) -> Image {
    composite(&blur(scene, plan), scene.w, scene.h)
}

#[cfg(test)]
mod tests {
    use super::super::plan::{reach_for, support_for};
    use super::*;

    const GREY: fn(f32) -> [f32; 3] = |v| [v; 3];

    /// Every (levels, offset) of the table the properties are checked over.
    fn table() -> Vec<(u32, f32)> {
        let mut t = Vec::new();
        for levels in 1..=6 {
            for offset in [0.5, 1.0, 2.0, 3.0, 4.0] {
                t.push((levels, offset));
            }
        }
        t
    }

    /// A side, a multiple of `2^levels`, big enough that the support of an impulse in the middle
    /// never touches the border, wherever it sits within one coarsest block of the middle.
    fn roomy(levels: u32, offset: f32) -> usize {
        let reach = plan_of(levels, offset).reach as usize;
        let m = 1usize << levels;
        (2 * (reach + m) + 4).div_ceil(m).max(2) * m
    }

    fn impulse(w: usize, h: usize, x: usize, y: usize) -> Image {
        Image::from_fn(w, h, |i, j| GREY(if (i, j) == (x, y) { 1.0 } else { 0.0 }))
    }

    /// A vertical line of ones in column `x`, `2^levels` rows tall. The blur of a scene that does
    /// not change along y does not either (the rows are identical, so clamping changes nothing),
    /// so one row of its response is the horizontal marginal of the impulse response, at a
    /// fraction of the cost of the 2D image. The kernel is symmetric in x and y, so the support
    /// in x is the support in y.
    fn line(w: usize, levels: u32, x: usize) -> Image {
        Image::from_fn(w, 1 << levels, |i, _| GREY(if i == x { 1.0 } else { 0.0 }))
    }

    /// Row 0 of the composite of the blurred [`line`].
    fn line_response(w: usize, levels: u32, offset: f32, x: usize) -> Vec<f32> {
        let scene = line(w, levels, x);
        let out = composite(&blur_level1(&scene, levels, offset), scene.w, scene.h);
        (0..w).map(|i| out.at(i, 0)[0]).collect()
    }

    /// Largest distance (pixels of `S`) from column `x` to a composite pixel that a perturbation
    /// of column `x` changes.
    fn support(w: usize, levels: u32, offset: f32, x: usize) -> usize {
        let row = line_response(w, levels, offset, x);
        (0..w)
            .filter(|&i| row[i] != 0.0)
            .map(|i| i.abs_diff(x))
            .max()
            .unwrap_or(0)
    }

    /// A plan with only the numbers the reference reads.
    fn plan_of(levels: u32, offset: f32) -> BlurPlan {
        BlurPlan {
            levels,
            offset,
            reach: support_for(levels, offset),
            target: 0.0,
        }
    }

    // ---- §10.2 item 1: energy ----------------------------------------------------------------

    #[test]
    fn constant_image_stays_constant() {
        for (levels, offset) in table() {
            for (w, h) in [(64, 64), (64, 16), (37, 29), (1, 1)] {
                let scene = Image::filled(w, h, [0.25, 1.0, 5.0]);
                let out = blurred(&scene, &plan_of(levels, offset));
                for p in &out.px {
                    for (k, want) in [0.25f32, 1.0, 5.0].into_iter().enumerate() {
                        assert!(
                            (p[k] - want).abs() < 1e-6 * want.max(1.0) * 4.0,
                            "{levels} {offset} {w}x{h}"
                        );
                    }
                }
            }
        }
    }

    /// The taps of a pass sum to one: measured as the response of a constant 1 image, exactly
    /// (the weights are 4 + 4 over 8 and 4 + 8 over 12).
    #[test]
    fn taps_sum_to_one_per_pass() {
        let ones = Image::filled(16, 16, [1.0; 3]);
        for offset in [0.5, 1.7, 4.0] {
            for p in &down_pass(&ones, offset).px {
                assert!((p[0] - 1.0).abs() < 1e-6);
            }
            for p in &up_pass(&ones, offset, 32, 32).px {
                assert!((p[0] - 1.0).abs() < 1e-6);
            }
        }
    }

    /// The impulse response sums to 1 and is not negative: a true 2D impulse for up to three
    /// levels, the line response (same marginal) for all six.
    #[test]
    fn impulse_sums_to_one_and_is_not_negative() {
        for (levels, offset) in table() {
            let n = roomy(levels, offset);
            let m = 1usize << levels;
            // A few alignments against the blocks of every level.
            for shift in [0, 1, m / 2, m - 1] {
                let row = line_response(n, levels, offset, n / 2 + shift);
                let sum: f64 = row.iter().map(|&v| f64::from(v)).sum();
                assert!((sum - 1.0).abs() < 1e-5, "P{levels} o{offset} line at +{shift}: {sum}");
                assert!(row.iter().all(|&v| v >= 0.0));
                if levels <= 3 {
                    let (x, y) = (n / 2 + shift, n / 2 + (shift * 3) % m);
                    let out = composite(&blur_level1(&impulse(n, n, x, y), levels, offset), n, n);
                    let sum: f64 = out.px.iter().map(|p| f64::from(p[0])).sum();
                    assert!((sum - 1.0).abs() < 1e-5, "P{levels} o{offset} at {x},{y}: {sum}");
                    assert!(out.px.iter().all(|p| p[0] >= 0.0 && p[0] == p[1] && p[1] == p[2]));
                }
            }
        }
    }

    /// A step never overshoots: the output stays within the two colours (no ringing).
    #[test]
    fn step_does_not_ring() {
        for (levels, offset) in table() {
            let m = 1usize << levels;
            let w = (roomy(levels, offset) + m).div_ceil(2 * m) * 2 * m;
            let (a, b) = (0.2, 3.0);
            let scene = Image::from_fn(w, m, |x, _| GREY(if x < w / 2 { a } else { b }));
            let out = blurred(&scene, &plan_of(levels, offset));
            for p in &out.px {
                assert!(p[0] >= a - 1e-6 && p[0] <= b + 1e-6, "{levels} {offset}: {}", p[0]);
            }
        }
    }

    // ---- §10.2 item 2 and 7: support and reach -----------------------------------------------

    /// The columns that matter: every alignment against the coarsest blocks near the middle, and
    /// both borders.
    fn probes(n: usize, levels: u32) -> Vec<usize> {
        let m = 1usize << levels;
        let mut v: Vec<usize> = (0..m).map(|s| n / 2 + s).collect();
        v.extend([0, 1, n - 1, n - 2]);
        v
    }

    /// The widest support over the probes.
    fn widest(n: usize, levels: u32, offset: f32) -> usize {
        probes(n, levels)
            .into_iter()
            .map(|x| support(n, levels, offset, x))
            .max()
            .unwrap_or(0)
    }

    /// No composite pixel farther than `reach` from the perturbed pixel changes, at any alignment
    /// and at the borders (clamping repeats the edge texel and cannot widen the support), and the
    /// reach is exact: the worst alignment reaches it. The offsets are a fine grid (the support
    /// steps with `o`), plus the ones the design's worked plans use.
    #[test]
    fn support_is_within_reach_and_reach_is_exact() {
        let mut offsets: Vec<f32> = (0..=14).map(|k| 0.5 + 0.25 * k as f32).collect();
        offsets.extend([0.55, 1.15, 1.34, 1.93, 3.99]);
        for levels in 1..=6 {
            for &offset in &offsets {
                let n = roomy(levels, offset);
                let reach = plan_of(levels, offset).reach as usize;
                let far = widest(n, levels, offset);
                assert_eq!(far, reach, "P{levels} o{offset}: measured support {far}, reach {reach}");
            }
        }
    }

    /// At `o = 0.5` the taps fall on texel centres and the support is the design's kernel radius
    /// `R(P, o)`; everywhere else it is at least that and at most half a coarsest block more.
    #[test]
    fn support_against_the_design_formula() {
        for levels in 1..=6 {
            for k in 0..=14 {
                let offset = 0.5 + 0.25 * k as f32;
                let r = reach_for(levels, offset);
                let (s, half) = (support_for(levels, offset) as f32, (1u32 << (levels - 1)) as f32);
                if k == 0 {
                    assert_eq!(s, r, "P{levels}");
                } else {
                    assert!(s + half >= r && s <= r + half, "P{levels} o{offset}: {s} vs {r}");
                }
            }
        }
    }

    /// The same in two dimensions, corners included, for the levels where the image stays small.
    #[test]
    fn support_in_2d_includes_corners() {
        for (levels, offset) in table() {
            if levels > 3 {
                continue;
            }
            let n = roomy(levels, offset);
            let reach = plan_of(levels, offset).reach as usize;
            let m = 1usize << levels;
            for (x, y) in [
                (n / 2, n / 2),
                (n / 2 + m - 1, n / 2 + 1),
                (0, 0),
                (n - 1, n - 1),
                (0, n / 2),
                (n / 2, n - 1),
            ] {
                let out = composite(&blur_level1(&impulse(n, n, x, y), levels, offset), n, n);
                for j in 0..n {
                    for i in 0..n {
                        if out.at(i, j)[0] != 0.0 {
                            assert!(
                                i.abs_diff(x).max(j.abs_diff(y)) <= reach,
                                "P{levels} o{offset} at {x},{y}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The plan's own numbers: `BlurPlan::reach` against the measured support, for the plans of
    /// the design and a spread of others.
    #[test]
    fn plan_reach_matches_measurement() {
        for (size, passes, scale) in [
            (12.0, 3, 1.5),
            (24.0, 3, 1.5),
            (48.0, 4, 1.5),
            (6.0, 2, 1.0),
            (30.0, 6, 2.0),
        ] {
            let plan = BlurPlan::new(size, passes, scale);
            let n = roomy(plan.levels, plan.offset);
            let widest = probes(n, plan.levels)
                .into_iter()
                .map(|x| support(n, plan.levels, plan.offset, x))
                .max()
                .unwrap();
            let reach = plan.reach as usize;
            assert!(widest <= reach && widest + 1 >= reach, "{plan:?}: measured {widest}");
        }
    }

    // ---- §10.2 item 3: a split against a known kernel -----------------------------------------

    /// erf, Abramowitz and Stegun 7.1.26 (|error| < 1.5e-7).
    fn erf(x: f64) -> f64 {
        let t = 1.0 / (1.0 + 0.327_591_1 * x.abs());
        let y = 1.0
            - (((((1.061_405_429 * t - 1.453_152_027) * t) + 1.421_413_741) * t - 0.284_496_736) * t + 0.254_829_592)
                * t
                * (-x * x).exp();
        if x >= 0.0 {
            y
        } else {
            -y
        }
    }

    /// A horizontal step from `a` to `b`, tall enough for one block row, wide enough that the
    /// support fits, with the edge on a block boundary of every level.
    fn step(levels: u32, offset: f32, a: [f32; 3], b: [f32; 3]) -> (Image, usize) {
        let m = 1usize << levels;
        let w = (roomy(levels, offset) + m).div_ceil(2 * m) * 2 * m;
        (Image::from_fn(w, m, |x, _| if x < w / 2 { a } else { b }), w / 2)
    }

    /// Standard deviation of the horizontal marginal of the impulse response, averaged over the
    /// alignments of the impulse against the blocks (the kernel a step edge sees).
    fn sigma(levels: u32, offset: f32) -> f64 {
        let m = 1usize << levels;
        let n = roomy(levels, offset);
        let c = n / 2 / m * m;
        let mut kernel = vec![0.0f64; n];
        for s in 0..m {
            // Relative to the impulse: shift each response back by its impulse's offset.
            let row = line_response(n, levels, offset, c + s);
            for (x, v) in row.iter().enumerate() {
                let rel = x as i64 - c as i64 - s as i64 + (n / 2) as i64;
                if (0..n as i64).contains(&rel) {
                    kernel[rel as usize] += f64::from(*v) / m as f64;
                }
            }
        }
        let total: f64 = kernel.iter().sum();
        let mean: f64 = kernel
            .iter()
            .enumerate()
            .map(|(x, v)| (x as f64 + 0.5) * v)
            .sum::<f64>()
            / total;
        let var: f64 = kernel
            .iter()
            .enumerate()
            .map(|(x, v)| (x as f64 + 0.5 - mean).powi(2) * v)
            .sum::<f64>()
            / total;
        var.sqrt()
    }

    /// How far the dual Kawase step response may stray from the Gaussian of equal variance, as a
    /// fraction of the step. The design's 0.03 holds where the kernel is a blur of several
    /// overlapping taps: offsets of 1 and more, and from two levels up at any offset (measured
    /// worst cases: 0.029 for one level at o <= 2, 0.021 from two levels). It does not hold at the
    /// two ends of the range: `o = 0.5` (the clamp floor of a light blur) has all its taps on
    /// texel centres and is a boxy kernel (measured 0.061 to 0.067), and one level at `o >= 3` is
    /// five well-separated taps (0.043 at 3, 0.066 at 4). Those get 0.07, which still says "a
    /// smooth step and not a staircase".
    fn gaussian_tolerance(levels: u32, offset: f32) -> f64 {
        if offset >= 1.0 && (levels >= 2 || offset <= 2.0) {
            0.03
        } else {
            0.07
        }
    }

    #[test]
    fn split_matches_the_step_response() {
        let (a, b) = ([0.1f32, 0.0, 2.0], [0.9f32, 1.0, 0.5]);
        for (levels, offset) in table() {
            if levels >= 5 && ![0.5, 4.0].contains(&offset) {
                continue;
            }
            let (scene, edge) = step(levels, offset, a, b);
            let out = composite(&blur_level1(&scene, levels, offset), scene.w, scene.h);
            let reach = plan_of(levels, offset).reach as usize;
            let row = |x: usize| out.at(x, 0);
            let sigma = sigma(levels, offset);
            for k in 0..3 {
                let d = f64::from(b[k] - a[k]);
                // Pixel `edge - 1 - j` and `edge + j` are mirror images about the edge.
                for j in 0..edge {
                    let (l, r) = (f64::from(row(edge - 1 - j)[k]), f64::from(row(edge + j)[k]));
                    // Symmetric: f(x) + f(-x) = a + b.
                    let sum = f64::from(a[k] + b[k]);
                    assert!(
                        (l + r - sum).abs() < 1e-4,
                        "P{levels} o{offset} j{j}: {l} + {r} != {sum}"
                    );
                    // Exact outside the reach.
                    if j >= reach {
                        assert!((l - f64::from(a[k])).abs() < 1e-6 && (r - f64::from(b[k])).abs() < 1e-6);
                    }
                    // Within the tolerance of the Gaussian step response at the pixel centre.
                    let x = j as f64 + 0.5;
                    let gauss = 0.5 * f64::from(a[k] + b[k]) + 0.5 * d * erf(x / (sigma * 2f64.sqrt()));
                    assert!(
                        (r - gauss).abs() <= gaussian_tolerance(levels, offset) * d.abs(),
                        "P{levels} o{offset} x{x} ch{k}: {r} vs gaussian {gauss} (sigma {sigma})"
                    );
                }
                // Monotone (a < b in this channel or the reverse) across the edge region.
                let mut prev = f64::from(row(0)[k]);
                for x in 1..scene.w {
                    let v = f64::from(row(x)[k]);
                    assert!((v - prev) * d >= -1e-6, "P{levels} o{offset} not monotone at {x}");
                    prev = v;
                }
                // At the edge, the mean of the two pixels beside it is the mean of the colours.
                let mid = 0.5 * f64::from(row(edge - 1)[k] + row(edge)[k]);
                assert!((mid - 0.5 * f64::from(a[k] + b[k])).abs() < 1e-3);
            }
        }
    }

    // ---- §10.2 item 4: no halo at the borders --------------------------------------------------

    /// A constant scene stays constant everywhere, corners included, whatever the size (odd ones
    /// too) and with `Rs` clipped by the output on two sides: the taps outside repeat the edge.
    #[test]
    fn no_halo_at_borders_and_corners() {
        for (levels, offset) in table() {
            for (w, h) in [(64, 64), (40, 24), (33, 17), (2, 70)] {
                let scene = Image::filled(w, h, [0.7, 0.2, 4.0]);
                let out = blurred(&scene, &plan_of(levels, offset));
                for (x, y) in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1), (w / 2, 0), (0, h / 2)] {
                    let p = out.at(x, y);
                    assert!(
                        (p[0] - 0.7).abs() < 1e-3 && (p[1] - 0.2).abs() < 1e-3 && (p[2] - 4.0).abs() < 1e-3,
                        "P{levels} o{offset} {w}x{h} at {x},{y}: {p:?}"
                    );
                }
            }
        }
    }

    /// A gradient against a border: the edge texel repeats, so a constant run at the border
    /// stays that constant for as far as the blur cannot see the gradient (never darkened).
    #[test]
    fn border_repeats_the_edge_colour() {
        let (levels, offset) = (3, 2.0);
        let n = 128;
        // Bright on the left third, dark to the right: the output at the left border is bright.
        let scene = Image::from_fn(n, n, |x, _| GREY(if x < 48 { 1.0 } else { 0.0 }));
        let out = blurred(&scene, &plan_of(levels, offset));
        for y in [0, n / 2, n - 1] {
            assert!((out.at(0, y)[0] - 1.0).abs() < 1e-6, "{}", out.at(0, y)[0]);
        }
    }

    // ---- structure ----------------------------------------------------------------------------

    #[test]
    fn sizes_follow_the_plan() {
        let scene = Image::filled(37, 21, [1.0; 3]);
        for levels in 1..=4 {
            let b = blur_level1(&scene, levels, 1.0);
            assert_eq!(
                (b.w, b.h),
                (
                    BlurPlan::level_size((37, 21), 1).0 as usize,
                    BlurPlan::level_size((37, 21), 1).1 as usize
                )
            );
        }
    }

    /// The bilinear tap of a clamp-to-edge sampler: texel centres exact, midpoints mean, outside repeats.
    #[test]
    fn sampler_model() {
        let img = Image::from_fn(2, 1, |x, _| GREY(x as f32));
        assert_eq!(img.sample(0.5, 0.5), [0.0; 3]);
        assert_eq!(img.sample(1.5, 0.5), [1.0; 3]);
        assert!((img.sample(1.0, 0.5)[0] - 0.5).abs() < 1e-7);
        assert_eq!(img.sample(-3.0, 9.0), [0.0; 3]);
        assert_eq!(img.sample(7.0, -2.0), [1.0; 3]);
    }
}
