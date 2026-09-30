//! Backdrop blur: the plan, the look and the CPU reference.
//!
//! This is the pure-CPU half of the blur (`docs/design/effects/00-contract.md` §4): the numbers
//! and the oracle, with no Vulkan in them. The GPU chain (EFX.6) and the backdrop tracker (EFX.8)
//! are written against this interface and tested against [`reference`].
//!
//! * [`plan`]: [`BlurPlan::new`] turns a radius in logical pixels, a pass ceiling and an output
//!   scale into `levels`, `offset` and `reach`; it also says which passes run, how big each level
//!   is and how to grow and clip a region into the input region `Rs`. `reach` is what every
//!   damage expansion adds around a region.
//! * [`look`]: [`BlurLook`] and [`look_reference`], what the composite does to `B` on the way to
//!   the frame.
//! * [`reference`]: the exact chain in FP32 ([`reference::blur`], [`reference::composite`]).
//! * this file: the colour working state ([`working_state`]) the blur runs in, and the CPU helpers
//!   [`to_working`] and [`from_working`] that say how the scene enters and leaves it.
//!
//! # Units and conventions
//!
//! Every length is **physical pixels** of the output unless named logical. Colours of the working
//! state are premultiplied RGB with alpha 1 (the scene beneath is opaque), linear light, 1.0 = SDR
//! white, in the output's primaries.

#![allow(dead_code)] // The GPU side (EFX.6) and the tracker (EFX.8) call it; until they land only the tests do.

pub mod look;
pub mod plan;
pub mod reference;

use smithay::backend::allocator::Fourcc;

use crate::color::math::{self, TfId};
use crate::color::{ImageDescription, Luminance, OutputColorState, TransferFunction};

#[allow(unused_imports)] // Re-exported for EFX.6 and EFX.8.
pub use look::{look_reference, BlurLook};
#[allow(unused_imports)]
pub use plan::BlurPlan;

/// The format of `S` and of every level: FP16, so values above 1.0 (HDR highlights in units of SDR
/// white) survive and nothing clamps. It is in `offscreen_formats` and is what the screenshot
/// editor's HDR freeze already uses.
pub const WORKING_FORMAT: Fourcc = Fourcc::Abgr16161616f;

/// The colour working state of an output's blur (§4.4): what the renderer is told with
/// `set_output_color` while it draws the scene beneath into `S`, and what the composite tags `B`
/// with.
///
/// The description is **extended linear** in the *output's primaries* (BT.2020 on a PQ output,
/// sRGB on an SDR one), with luminance `{ min 0, max = sdr_white, reference_white = sdr_white }`
/// so that 1.0 is SDR white and, with the output's `sdr_white` and `sdr_transfer`, sources that are
/// SDR-relative (sRGB, gamma) land at their own values and HDR sources (PQ, HLG) in units of SDR
/// white: `1000 cd/m2` at an `sdr_white` of 203 is 4.93. `hdr_to_sdr` is `Clip`: nothing in the
/// working state rolls off, and FP16 nothing clamps. The curve is what makes the blur linear: the
/// mean of the working values is the mean in light.
pub fn working_state(output: &OutputColorState) -> OutputColorState {
    let white = output.sdr_white;
    OutputColorState {
        description: ImageDescription {
            transfer: TransferFunction::ExtLinear,
            primaries: output.description.primaries,
            luminance: Luminance {
                min: 0.0,
                max: white,
                reference_white: white,
            },
            mastering: None,
            max_cll: None,
            max_fall: None,
        },
        sdr_white: white,
        sdr_transfer: output.sdr_transfer,
        hdr_to_sdr: crate::color::HdrToSdr::Clip,
    }
}

/// A source colour (straight RGB, `source`'s encoding) as the scene pass writes it into `S`: linear
/// light, 1.0 = SDR white, in the output's primaries.
///
/// This is the CPU statement of what the renderer's conversion to [`working_state`] has to do.
/// It is `math::conversion` with the destination scale pinned to `1 / sdr_white` for *every*
/// source: the existing scale is `1 / sdr_peak`, which for a PQ or HLG source is the source's own
/// reference white (right for an SDR display target, wrong for a working space that has to be
/// undone). It also decodes the sRGB and gamma-2.2 sources that `math::conversion` calls a
/// passthrough of an SDR-range output (they would otherwise come out still encoded), with the
/// output's `sdr_transfer` for sRGB the way the display would.
pub fn to_working(output: &OutputColorState, source: &ImageDescription, rgb: [f32; 3]) -> [f32; 3] {
    let working = working_state(output);
    let conversion = math::conversion(source, &working);
    let rgba = if conversion.is_identity() {
        // `is_passthrough` ignores that the working state is not encoded like the framebuffer;
        // decode the two SDR curves by hand.
        let tf = match source.transfer {
            TransferFunction::Gamma22 => TfId::Gamma22,
            _ => TfId::from_sdr_transfer(output.sdr_transfer),
        };
        let rgb = rgb.map(|v| v.clamp(0.0, 1.0));
        let lin = math::decode_rgb(tf, 1.0, rgb);
        [lin[0], lin[1], lin[2], 1.0]
    } else {
        let mut c = conversion;
        c.dst_scale = 1.0 / output.sdr_white;
        math::convert_pixel(&c, [rgb[0], rgb[1], rgb[2], 1.0])
    };
    [rgba[0], rgba[1], rgba[2]]
}

/// A colour of the working state as the composite writes it into the framebuffer: the output's
/// encoding (PQ, or the output's `sdr_transfer` on an SDR output), through the existing
/// conversion of an extended-linear source.
pub fn from_working(output: &OutputColorState, rgb: [f32; 3]) -> [f32; 3] {
    let working = working_state(output);
    let c = math::conversion(&working.description, output);
    let out = math::convert_pixel(&c, [rgb[0], rgb[1], rgb[2], 1.0]);
    [out[0], out[1], out[2]]
}

#[cfg(test)]
mod tests {
    use super::reference::{blurred, Image};
    use super::*;
    use crate::color::{MasteringDisplay, Primaries, SdrTransfer};

    fn hdr() -> OutputColorState {
        OutputColorState::hdr(None::<MasteringDisplay>, None, None, 203.0, SdrTransfer::Gamma22)
    }

    fn sdr(tf: SdrTransfer) -> OutputColorState {
        OutputColorState {
            sdr_transfer: tf,
            ..OutputColorState::SDR
        }
    }

    /// A step between two colours (straight values of `source`'s encoding) blurred in the working
    /// state; returns the encoded framebuffer value beside the edge.
    fn blurred_step(output: &OutputColorState, source: &ImageDescription, a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
        let (la, lb) = (to_working(output, source, a), to_working(output, source, b));
        let plan = BlurPlan {
            levels: 2,
            offset: 1.0,
            reach: 8,
            target: 0.0,
        };
        let scene = Image::from_fn(64, 4, |x, _| if x < 32 { la } else { lb });
        let out = blurred(&scene, &plan);
        let (l, r) = (out.at(31, 0), out.at(32, 0));
        from_working(output, [0, 1, 2].map(|k| 0.5 * (l[k] + r[k])))
    }

    #[test]
    fn working_state_is_linear_in_the_outputs_primaries() {
        let w = working_state(&hdr());
        assert_eq!(w.description.transfer, TransferFunction::ExtLinear);
        assert_eq!(w.description.primaries, Primaries::BT2020);
        assert_eq!(
            w.description.luminance,
            Luminance {
                min: 0.0,
                max: 203.0,
                reference_white: 203.0
            }
        );
        assert_eq!((w.sdr_white, w.sdr_transfer), (203.0, SdrTransfer::Gamma22));
        assert_eq!(w.hdr_to_sdr, crate::color::HdrToSdr::Clip);
        let s = working_state(&sdr(SdrTransfer::Srgb));
        assert_eq!(s.description.primaries, Primaries::SRGB);
        assert_eq!(s.sdr_transfer, SdrTransfer::Srgb);
        // One white level for the whole pipeline: a custom one is carried through.
        let mut o = hdr();
        o.sdr_white = 300.0;
        assert_eq!(working_state(&o).description.luminance.reference_white, 300.0);
    }

    /// §10.2 item 5, HDR: a step from 0 to 1000 cd/m2 blurs to the *linear* mean, 500 cd/m2, and
    /// that encodes to PQ(500), not to the mean of PQ(0) and PQ(1000).
    #[test]
    fn hdr_step_is_blurred_in_linear_light() {
        let out = hdr();
        let pq = ImageDescription::HDR_PQ_BT2020;
        let code = |nits: f32| math::inverse_eotf(TransferFunction::Pq, nits / math::PQ_PEAK);
        let edge = blurred_step(&out, &pq, [code(0.0); 3], [code(1000.0); 3]);
        let (linear_mean, code_mean) = (code(500.0), 0.5 * (code(0.0) + code(1000.0)));
        for v in edge {
            assert!((v - linear_mean).abs() < 2e-4, "{v} vs PQ(500) = {linear_mean}");
            // The encoded mean would be a very different (much darker) signal.
            assert!(
                (v - code_mean) / code_mean > 0.4,
                "{v} vs the mean of the codes {code_mean}"
            );
        }
        // 1000 cd/m2 is 4.93 of SDR white in the working state and round-trips.
        let w = to_working(&out, &pq, [code(1000.0); 3]);
        assert!((w[0] - 1000.0 / 203.0).abs() < 1e-3, "{w:?}");
        let back = from_working(&out, w);
        assert!((back[0] - code(1000.0)).abs() < 1e-4);
    }

    /// §10.2 item 5, SDR: an sRGB 0/255 split is the linear mean, 188 in sRGB, not 128.
    #[test]
    fn sdr_split_is_the_linear_mean() {
        let srgb = ImageDescription::SDR_SRGB;
        let edge = blurred_step(&sdr(SdrTransfer::Srgb), &srgb, [0.0; 3], [1.0; 3]);
        assert_eq!((edge[0] * 255.0).round(), 188.0, "{edge:?}");
        assert!(edge[0] > 0.7);
        // With the display-like 2.2 curve (the default) the mean lands at 0.5^(1/2.2) = 186.
        let edge = blurred_step(&sdr(SdrTransfer::Gamma22), &srgb, [0.0; 3], [1.0; 3]);
        assert_eq!((edge[0] * 255.0).round(), 186.0, "{edge:?}");
    }

    /// SDR content on a PQ output: white is SDR white (1.0), and round-trips to the same code.
    #[test]
    fn sdr_white_is_one_on_either_output() {
        for output in [hdr(), sdr(SdrTransfer::Gamma22), sdr(SdrTransfer::Srgb)] {
            let w = to_working(&output, &ImageDescription::SDR_SRGB, [1.0; 3]);
            assert!(w.iter().all(|v| (v - 1.0).abs() < 1e-4), "{w:?}");
            let grey = to_working(&output, &ImageDescription::SDR_SRGB, [0.5; 3]);
            let back = from_working(&output, grey);
            let direct = math::convert_pixel(
                &math::conversion(&ImageDescription::SDR_SRGB, &output),
                [0.5, 0.5, 0.5, 1.0],
            );
            for k in 0..3 {
                assert!((back[k] - direct[k]).abs() < 1e-4, "{back:?} vs {direct:?}");
            }
        }
    }

    /// Round trip of the scene through the working state equals the direct conversion, for the
    /// sources and outputs of §4.4 (the bound the GPU test of EFX.6 repeats).
    #[test]
    fn round_trip_equals_direct_conversion() {
        let mut gamma = ImageDescription::SDR_SRGB;
        gamma.transfer = TransferFunction::Gamma22;
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        let sources = [ImageDescription::SDR_SRGB, gamma, ImageDescription::HDR_PQ_BT2020, hlg];
        for output in [hdr(), sdr(SdrTransfer::Gamma22)] {
            for source in &sources {
                for rgb in [[0.2, 0.4, 0.6], [0.5, 0.5, 0.5], [0.05, 0.6, 0.3]] {
                    let through = from_working(&output, to_working(&output, source, rgb));
                    let direct = math::convert_pixel(&math::conversion(source, &output), [rgb[0], rgb[1], rgb[2], 1.0]);
                    // The direct conversion clips to the framebuffer range, the working state does not.
                    for k in 0..3 {
                        let want = direct[k].clamp(0.0, 1.0);
                        assert!(
                            (through[k].clamp(0.0, 1.0) - want).abs() < 1e-4,
                            "{:?} on hdr={}: {through:?} vs {direct:?}",
                            source.transfer,
                            output.is_hdr()
                        );
                    }
                }
            }
        }
    }

    /// Highlights survive and are only scaled by `brightness`: 5.0 stays 5.0 in a constant region.
    #[test]
    fn highlights_survive_the_chain_and_brightness_scales_them() {
        let plan = BlurPlan::new(24.0, 3, 1.5);
        let scene = Image::filled(64, 64, [5.0, 5.0, 5.0]);
        let b = blurred(&scene, &plan);
        assert!(b.px.iter().all(|p| (p[0] - 5.0).abs() < 1e-5));
        let look = BlurLook {
            brightness: 0.8,
            ..BlurLook::NEUTRAL
        };
        let out = look_reference(b.at(10, 10), &look, (10, 10));
        assert!((out[0] - 4.0).abs() < 1e-4, "{out:?}");
        // On a PQ output, a 5.0 highlight is about 1015 cd/m2 and encodes above the SDR white code.
        let code = from_working(&hdr(), [5.0; 3]);
        assert!(code[0] > from_working(&hdr(), [1.0; 3])[0]);
    }
}
