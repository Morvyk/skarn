//! The look of a blurred backdrop: brightness, contrast, vibrancy and noise, applied by the
//! composite on the way from `B` to the frame (`docs/design/effects/00-contract.md` §4.4).
//!
//! [`look_reference`] is the CPU oracle of `shaders/backdrop.frag` (EFX.6). It works on one
//! colour of the **working state** ([`super::working_state`]): linear light, 1.0 = SDR white,
//! values above 1.0 are HDR highlights, in the output's primaries. The look never changes `B`
//! (the blur); it is the last thing the composite does, so a rule that only changes the look
//! re-runs no blur.
//!
//! # Order and formulas
//!
//! With `c` the linear colour from `B` (clamped at 0):
//!
//! 1. `v = c * brightness`;
//! 2. the SDR-range part `u = min(v, 1)` goes to a display-referred signal `e = u^(1/2.2)`
//!    (per channel), and the part above white `h = v - u` is kept aside;
//! 3. contrast about mid-grey: `e' = (e - 0.5) * contrast + 0.5`;
//! 4. vibrancy: `k = vibrancy * (1 - (1 - vibrancy_darkness) * (1 - luma(e')))`, then `e'' = luma(e') +
//!    (e' - luma(e')) * (1 + k)`; `luma` is Rec. 709 (`0.2126 r + 0.7152 g + 0.0722 b`). Greys stay grey,
//!    luma is kept, and with `vibrancy_darkness = 0` the boost grows with brightness while `1` boosts
//!    evenly;
//! 5. noise: `e''' = e'' + (hash(pixel) - 0.5) * noise`, the same value on all three channels (grain,
//!    not colour speckle);
//! 6. back to light: `clamp(e''', 0, 1)^2.2 + h`.
//!
//! HDR highlights are therefore only scaled by `brightness`: contrast, vibrancy and noise work in
//! the SDR range, where "mid-grey" and "saturation" mean something. The 2.2 power is a fixed
//! perceptual stand-in for the display's curve, not the output's `sdr_transfer`: the look is the
//! same on every output.

/// The look parameters (`[blur]` and the per-rule `blur_*` fields, after the rules are resolved).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurLook {
    /// Grain amplitude in the encoded signal, `0 ..= 0.2`: the noise is `+-noise / 2`.
    pub noise: f32,
    /// Multiplier on the linear colour, `0 ..= 2`.
    pub brightness: f32,
    /// Contrast about mid-grey of the SDR-range part, `0 ..= 2`.
    pub contrast: f32,
    /// Saturation boost, `0 ..= 1`.
    pub vibrancy: f32,
    /// How much the boost favours dark colours, `0 ..= 1` (0: proportional to luma, 1: even).
    pub vibrancy_darkness: f32,
}

impl BlurLook {
    /// A pure blur: the composite is `B` as it is.
    pub const NEUTRAL: BlurLook = BlurLook {
        noise: 0.0,
        brightness: 1.0,
        contrast: 1.0,
        vibrancy: 0.0,
        vibrancy_darkness: 0.0,
    };

    /// Whether the look changes nothing (the composite can skip the arithmetic).
    pub fn is_neutral(&self) -> bool {
        self.noise == 0.0 && self.brightness == 1.0 && self.contrast == 1.0 && self.vibrancy == 0.0
    }
}

impl Default for BlurLook {
    fn default() -> Self {
        BlurLook::NEUTRAL
    }
}

/// The exponent of the display-referred signal the look works in.
pub const LOOK_GAMMA: f32 = 2.2;

/// Rec. 709 luma weights, applied to the encoded signal.
pub const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

fn luma(rgb: [f32; 3]) -> f32 {
    LUMA[0] * rgb[0] + LUMA[1] * rgb[1] + LUMA[2] * rgb[2]
}

/// The static grain at a pixel, in `[0, 1)` with mean 0.5: a pure function of the pixel position in
/// the output (`x`, `y` physical), so a still screen never shimmers and a moving window does not
/// drag its grain along. An integer hash (Wellons' `lowbias32`, which the shader repeats in GLSL
/// `uint` arithmetic bit for bit), 24 bits of it kept so the value is exact in FP32.
pub fn noise_hash(x: u32, y: u32) -> f32 {
    fn mix(mut h: u32) -> u32 {
        h ^= h >> 16;
        h = h.wrapping_mul(0x7feb_352d);
        h ^= h >> 15;
        h = h.wrapping_mul(0x846c_a68b);
        h ^ (h >> 16)
    }
    let h = mix(x ^ mix(y ^ 0x68bc_21eb));
    (h >> 8) as f32 / 16_777_216.0
}

/// The composite's colour for the blurred colour `rgb` (working state: linear, 1.0 = SDR white)
/// at output pixel `pixel` (physical `x`, `y`). See the module documentation for the order.
pub fn look_reference(rgb: [f32; 3], look: &BlurLook, pixel: (u32, u32)) -> [f32; 3] {
    let grain = (noise_hash(pixel.0, pixel.1) - 0.5) * look.noise;
    let mut signal = [0.0; 3];
    let mut highlight = [0.0; 3];
    for k in 0..3 {
        let v = rgb[k].max(0.0) * look.brightness;
        let u = v.min(1.0);
        highlight[k] = v - u;
        let e = u.powf(1.0 / LOOK_GAMMA);
        signal[k] = (e - 0.5) * look.contrast + 0.5;
    }
    let y = luma(signal);
    let boost = look.vibrancy * (1.0 - (1.0 - look.vibrancy_darkness) * (1.0 - y));
    let mut out = [0.0; 3];
    for k in 0..3 {
        let e = y + (signal[k] - y) * (1.0 + boost) + grain;
        out[k] = e.clamp(0.0, 1.0).powf(LOOK_GAMMA) + highlight[k];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HYPRLAND: BlurLook = BlurLook {
        noise: 0.0117,
        brightness: 0.8172,
        contrast: 0.8916,
        vibrancy: 0.1696,
        vibrancy_darkness: 0.0,
    };

    fn close(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
        (0..3).all(|k| (a[k] - b[k]).abs() <= tol * b[k].abs().max(1.0))
    }

    /// Encoded signal of a linear colour, as the look computes it.
    fn encoded(rgb: [f32; 3]) -> [f32; 3] {
        rgb.map(|v| v.min(1.0).powf(1.0 / LOOK_GAMMA))
    }

    #[test]
    fn neutral_look_is_the_identity() {
        assert!(BlurLook::NEUTRAL.is_neutral());
        assert!(!HYPRLAND.is_neutral());
        for rgb in [
            [0.0, 0.0, 0.0],
            [0.18, 0.18, 0.18],
            [1.0, 1.0, 1.0],
            [0.9, 0.3, 0.05],
            [0.02, 0.5, 0.97],
            [5.0, 5.0, 5.0],
            [4.9, 0.4, 1.3],
        ] {
            for pixel in [(0, 0), (17, 401), (3839, 2159)] {
                let out = look_reference(rgb, &BlurLook::NEUTRAL, pixel);
                assert!(close(out, rgb, 2e-6), "{rgb:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn contrast_pivots_at_mid_grey() {
        // Mid-grey of the encoded signal (0.5) is 0.5^2.2 in linear light.
        let mid = 0.5f32.powf(LOOK_GAMMA);
        for contrast in [0.0, 0.5, 1.0, 1.7, 2.0] {
            let look = BlurLook {
                contrast,
                ..BlurLook::NEUTRAL
            };
            let out = look_reference([mid; 3], &look, (5, 5));
            assert!(close(out, [mid; 3], 1e-5), "contrast {contrast}: {out:?}");
        }
        // Zero contrast flattens everything to it; raising it pushes away from it.
        let flat = look_reference(
            [0.9, 0.05, 0.4],
            &BlurLook {
                contrast: 0.0,
                ..BlurLook::NEUTRAL
            },
            (0, 0),
        );
        assert!(close(flat, [mid; 3], 1e-5));
        let (dark, light) = (0.1f32, 0.6f32);
        let look = BlurLook {
            contrast: 1.5,
            ..BlurLook::NEUTRAL
        };
        assert!(look_reference([dark; 3], &look, (0, 0))[0] < dark);
        assert!(look_reference([light; 3], &look, (0, 0))[0] > light);
    }

    #[test]
    fn brightness_scales_light_and_highlights() {
        let look = BlurLook {
            brightness: 0.5,
            ..BlurLook::NEUTRAL
        };
        // Linear light is scaled: half of 0.4 is 0.2, and 5.0 (an HDR highlight) is 2.5.
        assert!(close(look_reference([0.4; 3], &look, (1, 2)), [0.2; 3], 1e-5));
        assert!(close(look_reference([5.0; 3], &look, (1, 2)), [2.5; 3], 1e-5));
        let look = BlurLook {
            brightness: 2.0,
            ..BlurLook::NEUTRAL
        };
        assert!(close(look_reference([5.0; 3], &look, (1, 2)), [10.0; 3], 1e-5));
        assert!(close(look_reference([0.3; 3], &look, (1, 2)), [0.6; 3], 1e-5));
    }

    /// Only the SDR-range part is touched by contrast and vibrancy: what is above white is added
    /// back unchanged.
    #[test]
    fn highlights_bypass_contrast_and_vibrancy() {
        let look = BlurLook {
            contrast: 1.8,
            vibrancy: 1.0,
            ..BlurLook::NEUTRAL
        };
        let out = look_reference([3.0, 1.0, 0.0], &look, (0, 0));
        // Channel 0 is 2.0 above white, which survives exactly on top of whatever the SDR part did.
        let sdr = look_reference([1.0, 1.0, 0.0], &look, (0, 0));
        assert!((out[0] - (sdr[0] + 2.0)).abs() < 1e-5, "{out:?} vs {sdr:?}");
        assert!((out[1] - sdr[1]).abs() < 1e-6 && (out[2] - sdr[2]).abs() < 1e-6);
    }

    #[test]
    fn vibrancy_keeps_greys_grey_and_luma() {
        let look = BlurLook {
            vibrancy: 0.8,
            vibrancy_darkness: 0.3,
            ..BlurLook::NEUTRAL
        };
        for g in [0.0, 0.03, 0.2, 0.6, 1.0] {
            let out = look_reference([g; 3], &look, (9, 9));
            assert!(close(out, [g; 3], 1e-5), "grey {g}: {out:?}");
        }
        // A colour keeps the luma of its encoded signal and gains saturation.
        let rgb = [0.5, 0.2, 0.1];
        let out = look_reference(rgb, &look, (9, 9));
        let (before, after) = (encoded(rgb), encoded(out));
        assert!((luma(before) - luma(after)).abs() < 1e-5, "{before:?} {after:?}");
        let spread = |e: [f32; 3]| e[0].max(e[1]).max(e[2]) - e[0].min(e[1]).min(e[2]);
        assert!(spread(after) > spread(before) * 1.1);
        // `vibrancy_darkness` 1 boosts everything evenly, 0 favours what is already bright.
        let dark = [0.05, 0.02, 0.01];
        let gain = |d: f32| {
            let l = BlurLook {
                vibrancy: 0.8,
                vibrancy_darkness: d,
                ..BlurLook::NEUTRAL
            };
            let out = encoded(look_reference(dark, &l, (0, 0)));
            spread(out) / spread(encoded(dark))
        };
        assert!(gain(1.0) > gain(0.0) + 0.3, "{} {}", gain(1.0), gain(0.0));
    }

    #[test]
    fn noise_is_static_zero_mean_and_bounded() {
        let look = BlurLook {
            noise: 0.1,
            ..BlurLook::NEUTRAL
        };
        // A pure function of the pixel: the same every time, different between pixels.
        let a = look_reference([0.3; 3], &look, (40, 77));
        assert_eq!(a, look_reference([0.3; 3], &look, (40, 77)));
        assert_ne!(a, look_reference([0.3; 3], &look, (41, 77)));
        // The same grain on the three channels of a grey.
        assert!(a[0] == a[1] && a[1] == a[2]);
        // In the encoded signal the grain is uniform in +-noise/2 with mean 0.
        let e0 = 0.3f32.powf(1.0 / LOOK_GAMMA);
        let (mut sum, mut lo, mut hi, mut n) = (0.0f64, f32::MAX, f32::MIN, 0u32);
        for y in 0..256 {
            for x in 0..256 {
                let out = look_reference([0.3; 3], &look, (x, y));
                let d = out[0].powf(1.0 / LOOK_GAMMA) - e0;
                sum += f64::from(d);
                lo = lo.min(d);
                hi = hi.max(d);
                n += 1;
            }
        }
        let mean = sum / f64::from(n);
        assert!(mean.abs() < 0.0005, "mean {mean}");
        assert!(hi <= 0.05 + 1e-5 && lo >= -0.05 - 1e-5, "{lo} {hi}");
        assert!(hi > 0.049 && lo < -0.049, "amplitude {lo} {hi}");
        // Noise scales with the amplitude and vanishes at 0.
        let quiet = look_reference([0.3; 3], &BlurLook { noise: 0.0, ..look }, (40, 77));
        assert!(close(quiet, [0.3; 3], 1e-5));
    }

    #[test]
    fn hash_is_uniform_enough() {
        let mut buckets = [0u32; 16];
        for y in 0..128 {
            for x in 0..128 {
                let h = noise_hash(x, y);
                assert!((0.0..1.0).contains(&h));
                buckets[(h * 16.0) as usize] += 1;
            }
        }
        // 1024 expected per bucket.
        assert!(buckets.iter().all(|&c| (900..1150).contains(&c)), "{buckets:?}");
        // Row and column are not interchangeable (no diagonal mirror artefacts).
        assert_ne!(noise_hash(3, 9), noise_hash(9, 3));
    }

    #[test]
    fn the_defaults_darken_and_keep_white_below_clipping() {
        // A sanity value of Hyprland's look: white is darkened (brightness 0.8172), black stays near black.
        let white = look_reference([1.0; 3], &HYPRLAND, (100, 100));
        assert!(white[0] < 0.85 && white[0] > 0.6, "{white:?}");
        let black = look_reference([0.0; 3], &HYPRLAND, (100, 100));
        assert!(black.iter().all(|&v| (0.0..0.01).contains(&v)), "{black:?}");
    }
}
