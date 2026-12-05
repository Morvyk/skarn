//! Exact colour maths: transfer functions, chromaticity matrices and per-draw conversions.
//!
//! The CPU implementation here is the reference for the GLSL in `shaders/color.glsl`, which
//! mirrors it function by function; the unit tests pin the constants against published
//! values. Everything is `f32` because that is what the shaders use.
//!
//! Conventions:
//!
//! * [`eotf`] decodes an encoded value to linear light *relative to the curve's own nominal
//!   peak*: 1.0 is 10000 cd/m² for PQ, and the description's `luminance.max` for HLG and for
//!   every SDR-relative curve (sRGB, the power curves, extended linear), which equals
//!   reference white for all the SDR defaults.
//! * [`conversion`] turns those relative values into cd/m² (`src_scale`), converts the
//!   primaries with an exact chromaticity-derived matrix (Bradford-adapted when the white
//!   points differ) and re-encodes for the output (`dst_scale`, `dst_tf`). SDR-relative
//!   sources land with their reference white on the output's configured SDR white (so a
//!   description with `max > reference_white` is scaled up by that ratio, see
//!   [`sdr_range_scale`]); sRGB-tagged sources are decoded with the output's `sdr_transfer`
//!   (gamma 2.2 by default) so that SDR content looks exactly as it does when the output is
//!   in SDR mode, while extended sRGB always uses the piecewise curve it is defined with.
//! * The bounded curves (sRGB, the power curves, BT.1886) clamp their input to `[0, 1]`
//!   before decoding (`src_clamp`), so an FP16 buffer with values above 1.0 looks the same
//!   in HDR mode as it does on an 8-bit SDR framebuffer; the extended curves do not.
//! * HLG applies the BT.2100 OOTF with the system gamma of the description's peak
//!   luminance ([`hlg_system_gamma`]), carried to the shader in `src_power`.
//! * A source that [`OutputColorState::is_passthrough`] accepts gets the identity conversion
//!   (flagged `identity`); neither the CPU nor the GPU path touches those pixel values.
//! * Absolute HDR content (PQ, HLG) on an SDR output is scaled so that the *source's*
//!   reference white lands on SDR white and then *clipped* to the SDR range: a plain clip,
//!   not a tone mapper. Out-of-gamut colours are clipped per channel the same way.
//! * The one exception is an SDR target whose state asks for [`HdrToSdr::Rolloff`] (only the
//!   native screenshot's stills do): HDR-tagged sources then go through [`Rolloff`] right
//!   after decoding, which leaves everything up to a knee below reference white untouched
//!   and brings the source's peak down to reference white. SDR sources are converted exactly
//!   as with the clip, so they stay bit-exact ("white stays white").

use super::{
    Chromaticity, HdrToSdr, ImageDescription, Luminance, OutputColorState, Primaries, SdrTransfer, TransferFunction,
};

/// Transfer function identifiers shared with the shaders (`shaders/color.glsl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TfId {
    /// No curve (values already in the target encoding).
    Identity = 0,
    /// sRGB piecewise curve, mirrored for negative values and extended above 1.0.
    Srgb = 1,
    /// Pure 2.2 power curve.
    Gamma22 = 2,
    /// Pure 2.8 power curve.
    Gamma28 = 3,
    /// BT.1886: pure 2.4 power curve.
    Bt1886 = 4,
    /// Linear.
    Linear = 5,
    /// SMPTE ST 2084 perceptual quantizer.
    Pq = 6,
    /// BT.2100 hybrid log-gamma (inverse OETF plus the OOTF; the system gamma travels in
    /// `Conversion::src_power`, see [`hlg_system_gamma`]).
    Hlg = 7,
    /// Pure power curve with the exponent carried alongside (`Conversion::src_power` for a
    /// source, `Conversion::dst_power` for the output: a display's own curve, from its ICC
    /// profile).
    Power = 8,
}

/// How a power curve of the output travels to the shaders: this plus its exponent, in the slot
/// of the destination curve's identifier (`shaders/color.glsl`: `DST_POWER_BASE`).
pub const DST_POWER_BASE: f32 = 100.0;

impl TfId {
    /// The identifier as the shaders receive it (a float push constant).
    pub fn as_f32(self) -> f32 {
        self as u32 as f32
    }

    /// The shader identifier and the power exponent for a source transfer function decoded
    /// with its own curve (HLG gets the nominal 1000 cd/m² system gamma).
    pub fn from_transfer(tf: TransferFunction) -> (TfId, f32) {
        match tf {
            TransferFunction::Srgb | TransferFunction::ExtSrgb => (TfId::Srgb, 1.0),
            TransferFunction::Gamma22 => (TfId::Gamma22, 2.2),
            TransferFunction::Gamma28 => (TfId::Gamma28, 2.8),
            TransferFunction::Bt1886 => (TfId::Bt1886, 2.4),
            TransferFunction::ExtLinear => (TfId::Linear, 1.0),
            TransferFunction::Pq => (TfId::Pq, 1.0),
            TransferFunction::Hlg => (TfId::Hlg, HLG_GAMMA),
            TransferFunction::Power(p) => (TfId::Power, sane_power(p)),
        }
    }

    /// Whether the curve is bounded to `[0, 1]` by definition, so that input outside that
    /// range must be clamped before decoding (PQ and HLG clamp inside their own formulae).
    pub fn clamps_input(self) -> bool {
        matches!(self, TfId::Gamma22 | TfId::Gamma28 | TfId::Bt1886 | TfId::Power)
    }

    /// The identifier of the curve used to decode (and, on SDR outputs, encode) SDR content.
    pub fn from_sdr_transfer(tf: SdrTransfer) -> TfId {
        match tf {
            SdrTransfer::Gamma22 => TfId::Gamma22,
            SdrTransfer::Srgb => TfId::Srgb,
        }
    }
}

/// SMPTE ST 2084 constant `m1 = 2610 / 16384`.
pub const PQ_M1: f32 = 2610.0 / 16384.0;
/// SMPTE ST 2084 constant `m2 = 2523 / 4096 * 128`.
pub const PQ_M2: f32 = 2523.0 / 4096.0 * 128.0;
/// SMPTE ST 2084 constant `c1 = 3424 / 4096`.
pub const PQ_C1: f32 = 3424.0 / 4096.0;
/// SMPTE ST 2084 constant `c2 = 2413 / 4096 * 32`.
pub const PQ_C2: f32 = 2413.0 / 4096.0 * 32.0;
/// SMPTE ST 2084 constant `c3 = 2392 / 4096 * 32`.
pub const PQ_C3: f32 = 2392.0 / 4096.0 * 32.0;
/// The luminance PQ encodes as 1.0, cd/m².
pub const PQ_PEAK: f32 = 10000.0;

/// BT.2100 HLG constant `a`.
pub const HLG_A: f32 = 0.178_832_77;
/// BT.2100 HLG constant `b = 1 - 4a`.
pub const HLG_B: f32 = 0.284_668_92;
/// BT.2100 HLG constant `c = 0.5 - a ln(4a)`.
pub const HLG_C: f32 = 0.559_910_7;
/// HLG system gamma for the nominal 1000 cd/m² display.
pub const HLG_GAMMA: f32 = 1.2;
/// The peak luminance the nominal HLG system gamma belongs to, cd/m².
pub const HLG_NOMINAL_PEAK: f32 = 1000.0;
/// BT.2020 luminance coefficients used by the HLG OOTF.
pub const HLG_LUMA: [f32; 3] = [0.2627, 0.6780, 0.0593];

/// Bradford cone response matrix (row-major), used for chromatic adaptation.
pub const BRADFORD: [f32; 9] = [
    0.8951, 0.2664, -0.1614, //
    -0.7502, 1.7135, 0.0367, //
    0.0389, -0.0685, 1.0296,
];

/// The row-major 3x3 identity matrix.
pub const IDENTITY3: [f32; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];

/// Everything a draw needs to convert a source encoding into the output encoding.
///
/// Pipeline (all in the fragment shader): `decode(src_tf, clamp?(v)) * src_scale` gives
/// linear light in cd/m²; `matrix * rgb` converts primaries; `encode(dst_tf, rgb * dst_scale)`
/// produces the framebuffer value. For a passthrough conversion `is_identity()` is true and
/// the shader does no arithmetic at all.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conversion {
    /// Curve used to decode the source.
    pub src_tf: TfId,
    /// Exponent for `TfId::Power` sources, the OOTF system gamma for `TfId::Hlg` sources
    /// (unused otherwise).
    pub src_power: f32,
    /// Whether the source values are clamped to `[0, 1]` before decoding (bounded curves).
    pub src_clamp: bool,
    /// cd/m² per decoded unit of the source.
    pub src_scale: f32,
    /// Row-major 3x3 RGB-to-RGB matrix (source primaries to output primaries).
    pub matrix: [f32; 9],
    /// Curve used to encode for the output.
    pub dst_tf: TfId,
    /// Multiplier applied to linear cd/m² before encoding (e.g. `1 / 10000` for PQ).
    pub dst_scale: f32,
    /// Exponent for a `TfId::Power` output curve (unused otherwise).
    pub dst_power: f32,
    /// Whether the conversion is a bit-exact passthrough.
    pub identity: bool,
    /// The roll-off applied to the decoded cd/m², before the primaries matrix. `None`
    /// everywhere but [`HdrToSdr::Rolloff`] conversions of HDR-tagged sources whose peak
    /// exceeds reference white.
    pub tone: Option<Rolloff>,
}

impl Conversion {
    /// The identity conversion.
    pub const IDENTITY: Conversion = Conversion {
        src_tf: TfId::Identity,
        src_power: 1.0,
        src_clamp: false,
        src_scale: 1.0,
        matrix: IDENTITY3,
        dst_tf: TfId::Identity,
        dst_scale: 1.0,
        dst_power: 2.2,
        identity: true,
        tone: None,
    };

    /// The output curve as the shaders receive it: its identifier, or for a power curve
    /// [`DST_POWER_BASE`] plus the exponent.
    pub fn dst_code(&self) -> f32 {
        match self.dst_tf {
            TfId::Power => DST_POWER_BASE + self.dst_power,
            tf => tf.as_f32(),
        }
    }

    /// Whether the conversion is a bit-exact passthrough.
    pub fn is_identity(&self) -> bool {
        self.identity
    }
}

/// The default knee of the roll-off, relative to reference white (`[screenshot]
/// tone_mapping_knee`).
pub const ROLLOFF_KNEE: f32 = 0.9;

/// Peaks at most this far above reference white are clipped rather than rolled off: the clip
/// is then all but exact, and the curve's slope would explode.
const ROLLOFF_MIN_RATIO: f32 = 1.01;

/// "White stays white": the tone curve for HDR content on an SDR target (S1 contract A18).
///
/// With x = m / `lref` for the brightest channel m, k = `knee` and S = `s_peak`:
///
/// ```text
/// x <= k:  y = x
/// x >  k:  s = (x - k) / (1 - k),  y = k + (1 - k) * min(1, s * (1 + s / S²) / (1 + s))
/// ```
///
/// and the RGB triple is scaled by y / x, which keeps hue and saturation in linear light.
/// Everything up to the knee is left alone (an HDR image's shadows and midtones are exactly
/// what the clip gives), the curve is C¹ at the knee and strictly increasing above it, and the
/// peak (x = w, S = (w - k) / (1 - k)) lands exactly on reference white. HDR paper white
/// (x = 1) comes out at (1 + k) / 2 + (1 - k) / (2 S²): 0.950 for k = 0.9 and any peak from
/// 400 to 10000 cd/m², 249 of 255 after gamma 2.2. `shaders/color.glsl` `rolloff_maxrgb` is the
/// GPU copy.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rolloff {
    /// Reference white, cd/m² (x = m / lref).
    pub lref: f32,
    /// The knee, relative to reference white.
    pub knee: f32,
    /// S = (w - knee) / (1 - knee), w = peak / lref.
    pub s_peak: f32,
}

impl Rolloff {
    /// The curve for content peaking at `peak` cd/m² against reference white `lref`, with
    /// knee `knee`. `None` when `peak <= 1.01 * lref`, when a value is not finite or not
    /// positive, or when `knee` is not in (0, 1): the clip is then exact (or all there is).
    pub fn new(lref: f32, peak: f32, knee: f32) -> Option<Rolloff> {
        let sane = |v: f32| v.is_finite() && v > 0.0;
        if !sane(lref) || !sane(peak) || !(knee > 0.0 && knee < 1.0) {
            return None;
        }
        let w = peak / lref;
        if w <= ROLLOFF_MIN_RATIO {
            return None;
        }
        Some(Rolloff {
            lref,
            knee,
            s_peak: (w - knee) / (1.0 - knee),
        })
    }

    /// The curve's factor for a brightest channel of `m` cd/m²: y / x, or `None` at or below
    /// the knee, where the value is returned untouched.
    fn factor(&self, m: f32) -> Option<f32> {
        let x = m / self.lref;
        if x <= self.knee {
            return None;
        }
        let s = (x - self.knee) / (1.0 - self.knee);
        let h = (s * (1.0 + s / (self.s_peak * self.s_peak)) / (1.0 + s)).min(1.0);
        Some((self.knee + (1.0 - self.knee) * h) / x)
    }

    /// The curve on one luminance in cd/m² (the tests' view of it; pixels go through
    /// [`Rolloff::map_rgb`]).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn map(&self, nits: f32) -> f32 {
        match self.factor(nits) {
            Some(f) => nits * f,
            None => nits,
        }
    }

    /// The curve on an RGB triple in cd/m², through its brightest channel: all three are
    /// scaled by the same factor.
    pub fn map_rgb(&self, rgb: [f32; 3]) -> [f32; 3] {
        match self.factor(rgb[0].max(rgb[1]).max(rgb[2])) {
            Some(f) => [rgb[0] * f, rgb[1] * f, rgb[2] * f],
            None => rgb,
        }
    }
}

/// The content peak of `source` in the cd/m² of a conversion with SDR white `sdr_white`
/// (03 SH-15 (a)): PQ: `max_cll`, else the mastering display's `max_luminance`, else 10000;
/// HLG: `luminance.max`; SDR-relative curves: `sdr_white` times [`sdr_range_scale`]. Metadata
/// that is not finite or not positive is skipped.
pub fn source_peak(source: &ImageDescription, sdr_white: f32) -> f32 {
    let sane = |v: f32| v.is_finite() && v > 0.0;
    match source.transfer {
        TransferFunction::Pq => source
            .max_cll
            .filter(|v| sane(*v))
            .or_else(|| source.mastering.map(|m| m.max_luminance).filter(|v| sane(*v)))
            .unwrap_or(PQ_PEAK),
        TransferFunction::Hlg => sane_hlg_peak(source.luminance.max),
        _ => sane_sdr_white(sdr_white) * sdr_range_scale(&source.luminance),
    }
}

/// A usable power-curve exponent (`1.0` when the value is nonsensical).
fn sane_power(p: f32) -> f32 {
    if p.is_finite() && p > 0.0 {
        p
    } else {
        1.0
    }
}

/// A usable SDR white level in cd/m² (the default when the value is nonsensical).
fn sane_sdr_white(white: f32) -> f32 {
    if white.is_finite() && white > 0.0 {
        white
    } else {
        OutputColorState::DEFAULT_SDR_WHITE
    }
}

/// A usable HLG peak luminance (the protocol default when the value is nonsensical).
fn sane_hlg_peak(peak: f32) -> f32 {
    if peak.is_finite() && peak > 0.0 {
        peak
    } else {
        Luminance::HLG.max
    }
}

/// A usable reference white in cd/m² (`default` when the value is nonsensical).
fn sane_reference_white(white: f32, default: f32) -> f32 {
    if white.is_finite() && white > 0.0 {
        white
    } else {
        default
    }
}

/// How far an SDR-relative description's encoded range extends above its reference white:
/// `luminance.max / luminance.reference_white` (1.0 for every SDR default, and whenever the
/// values are nonsensical). Encoded 1.0 decodes to `luminance.max`, and reference white has
/// to land on the output's SDR white, so the decoded values are scaled by `sdr_white` times
/// this ratio.
pub fn sdr_range_scale(luminance: &Luminance) -> f32 {
    let sane = |v: f32| v.is_finite() && v > 0.0;
    if sane(luminance.max) && sane(luminance.reference_white) {
        luminance.max / luminance.reference_white
    } else {
        1.0
    }
}

/// BT.2100 HLG system gamma for a display with nominal peak luminance `peak` (cd/m²):
/// `1.2 + 0.42 * log10(peak / 1000)`, exactly 1.2 at 1000 cd/m². Floored at 1.0 so that an
/// absurdly low peak cannot produce a gamma below the identity OOTF.
pub fn hlg_system_gamma(peak: f32) -> f32 {
    let gamma = HLG_GAMMA + 0.42 * (sane_hlg_peak(peak) / HLG_NOMINAL_PEAK).log10();
    gamma.max(1.0)
}

/// A usable `sdr_saturation`: within 0 ..= [`OutputColorState::MAX_SDR_SATURATION`], and 1.0
/// (exact) when the value is nonsensical.
fn sane_saturation(saturation: f32) -> f32 {
    if saturation.is_finite() {
        saturation.clamp(0.0, OutputColorState::MAX_SDR_SATURATION)
    } else {
        1.0
    }
}

/// The matrix (row-major, linear light in `primaries`) that scales a colour's saturation by
/// `saturation` around its own luminance: `rgb' = Y + saturation * (rgb - Y)`, with `Y` the
/// luminance of `rgb` in `primaries`. `None` for 1.0 (and a nonsensical value): nothing is to
/// be done then, and nothing is, so the conversion stays bit for bit what it was.
///
/// Every row sums to exactly what the luminance weights sum to, 1: white, black and every grey
/// are fixed points, and the luminance of every colour is kept. 0.0 leaves the luminance alone
/// (a grey picture). Above 1.0 a saturated colour leaves its gamut (a component goes below
/// zero); the primaries matrix then runs on those values, which is what lets sRGB content
/// reach into BT.2020, and only what is outside the output's gamut after it is clipped, by the
/// encode.
pub fn saturation_matrix(primaries: &Primaries, saturation: f32) -> Option<[f32; 9]> {
    let s = sane_saturation(saturation);
    if s == 1.0 {
        return None;
    }
    // The luminance of a colour is the Y row of its RGB-to-XYZ matrix, which sums to 1 (white
    // has Y = 1); divided by its sum so that a rounding error cannot tint a grey. Degenerate
    // primaries (the identity matrix: weights 0, 1, 0) fall back to BT.709's.
    let xyz = rgb_to_xyz(primaries);
    let sum = xyz[3] + xyz[4] + xyz[5];
    let usable = xyz[3..6].iter().all(|w| w.is_finite() && *w > 0.0) && sum.is_finite();
    let luma = if usable { [xyz[3] / sum, xyz[4] / sum, xyz[5] / sum] } else { [0.2126, 0.7152, 0.0722] };
    let rest = 1.0 - s;
    Some([
        s + rest * luma[0],
        rest * luma[1],
        rest * luma[2],
        rest * luma[0],
        s + rest * luma[1],
        rest * luma[2],
        rest * luma[0],
        rest * luma[1],
        s + rest * luma[2],
    ])
}

/// The curve, power exponent, input clamp and scale (cd/m² per unit) a description decodes
/// to. `hdr_display`: the target is a display in HDR mode ([`OutputColorState::hdr_display`]).
fn source_curve(source: &ImageDescription, sdr_tf: TfId, sdr_white: f32, hdr_display: bool) -> (TfId, f32, bool, f32) {
    let sdr_scale = sdr_white * sdr_range_scale(&source.luminance);
    match source.transfer {
        // Windows scRGB and its like on a display in HDR mode: absolute, as PQ and HLG are.
        // Its 1.0 is `luminance.max` cd/m² (80) and nothing of the SDR mapping moves it. On an
        // SDR display it has to be anchored somewhere, and its reference white lands on white
        // (the arm below: `sdr_white` cancels against the output's scale).
        TransferFunction::ExtLinear if hdr_display && source.is_absolute_linear() => {
            (TfId::Linear, 1.0, false, source.luminance.max)
        }
        // sRGB-tagged content is decoded the way the display would in SDR mode.
        TransferFunction::Srgb => (sdr_tf, 1.0, true, sdr_scale),
        // Extended sRGB is defined by the piecewise curve, continued outside [0, 1].
        TransferFunction::ExtSrgb => (TfId::Srgb, 1.0, false, sdr_scale),
        TransferFunction::Pq => (TfId::Pq, 1.0, false, PQ_PEAK),
        TransferFunction::Hlg => {
            let peak = sane_hlg_peak(source.luminance.max);
            (TfId::Hlg, hlg_system_gamma(peak), false, peak)
        }
        other => {
            let (tf, power) = TfId::from_transfer(other);
            (tf, power, tf.clamps_input(), sdr_scale)
        }
    }
}

/// Computes the conversion from `source` pixels to `output`'s framebuffer encoding.
///
/// The result is the identity exactly when `output.is_passthrough(source)`; otherwise the
/// source is decoded to cd/m², converted to the output primaries and encoded with the
/// output's curve: PQ, or the SDR curve scaled so that white becomes 1.0 and everything
/// brighter clips. On an SDR output "white" is the output's SDR white for SDR-relative
/// sources and the *source's* reference white for absolute (PQ, HLG) sources; the output's
/// `sdr_white` is an HDR-mode knob and does not move HDR content around in SDR mode. With
/// [`HdrToSdr::Rolloff`] an HDR-tagged source on an SDR output rolls off towards that white
/// instead of clipping at it ([`Conversion::tone`]); nothing else changes.
///
/// **What the SDR mapping may touch.** On a display in HDR mode (`output.hdr_display`) the
/// output's `sdr_white`, `sdr_transfer` and `sdr_saturation` shape SDR sources and nothing
/// else. Real HDR sources are converted from their own description alone:
///
/// * PQ: absolute by its curve (and the identity when the primaries are the framebuffer's);
/// * HLG: absolute through its own peak luminance;
/// * Windows scRGB ([`ImageDescription::is_absolute_linear`]): absolute, 1.0 = `luminance.max`.
///
/// `sdr_saturation` goes further and leaves every source that *could* carry HDR alone
/// ([`ImageDescription::is_hdr`]: extended sRGB, an SDR curve tagged with a wider range), though
/// the white of those follows `sdr_white` by their own definition.
pub fn conversion(source: &ImageDescription, output: &OutputColorState) -> Conversion {
    if output.is_passthrough(source) {
        return Conversion::IDENTITY;
    }
    let sdr_white = sane_sdr_white(output.sdr_white);
    let sdr_tf = TfId::from_sdr_transfer(output.sdr_transfer);
    let (src_tf, src_power, src_clamp, src_scale) = source_curve(source, sdr_tf, sdr_white, output.hdr_display);
    let mut matrix = primaries_matrix(&source.primaries, &output.description.primaries);
    // The saturation of SDR content in HDR mode: in the source's linear light, before its
    // primaries become the output's. It is part of the one matrix every draw already applies,
    // so the shader is the same and a source it does not concern has the very same matrix.
    if output.hdr_display && !source.is_hdr() {
        if let Some(saturation) = saturation_matrix(&source.primaries, output.sdr_saturation) {
            matrix = mul3(&matrix, &saturation);
        }
    }
    // The luminance that becomes 1.0 on an SDR output.
    let sdr_peak = match source.transfer {
        TransferFunction::Pq => sane_reference_white(source.luminance.reference_white, Luminance::PQ.reference_white),
        TransferFunction::Hlg => sane_reference_white(source.luminance.reference_white, Luminance::HLG.reference_white),
        _ => sdr_white,
    };
    let mut dst_power = Conversion::IDENTITY.dst_power;
    let (dst_tf, dst_scale) = match output.description.transfer {
        TransferFunction::Pq => (TfId::Pq, 1.0 / PQ_PEAK),
        TransferFunction::Hlg => (TfId::Hlg, 1.0 / sane_hlg_peak(output.description.luminance.max)),
        // The blur's working state: linear light with 1.0 at SDR white, whatever the source. The
        // source's own reference white (what `sdr_peak` is for PQ and HLG) is how an SDR *display*
        // clips; a working space has to be undone exactly, so every source scales by the output's
        // SDR white alone.
        TransferFunction::ExtLinear => (TfId::Linear, 1.0 / sdr_white),
        TransferFunction::Srgb | TransferFunction::ExtSrgb => (sdr_tf, 1.0 / sdr_peak),
        // A display that says what its curve is (an ICC profile's): encoded with that curve.
        other => {
            let (tf, power) = TfId::from_transfer(other);
            dst_power = power;
            (tf, 1.0 / sdr_peak)
        }
    };
    // The roll-off, only for HDR-tagged sources on an SDR target that asks for it: every SDR
    // source converts exactly as with the clip, and HDR targets have the room to show it all.
    let sdr_target = !matches!(
        output.description.transfer,
        TransferFunction::Pq | TransferFunction::Hlg | TransferFunction::ExtLinear
    );
    let tone = match output.hdr_to_sdr {
        HdrToSdr::Rolloff { knee, peak_cap } if sdr_target && source.is_hdr() => {
            Rolloff::new(sdr_peak, source_peak(source, sdr_white).min(peak_cap), knee)
        }
        _ => None,
    };
    Conversion {
        src_tf,
        src_power,
        src_clamp,
        src_scale,
        matrix,
        dst_tf,
        dst_scale,
        dst_power,
        identity: false,
        tone,
    }
}

/// Final display resolve: decode the already composed output, multiply linear light
/// once, then encode with the same curve. No gamut conversion or tone mapping.
/// Captures never use this conversion, nor do client preferred image descriptions.
pub fn presentation_brightness(output: &OutputColorState, brightness: f32) -> Conversion {
    presentation(output, brightness, NO_TINT)
}

/// No tint: every channel as it is.
pub const NO_TINT: [f32; 3] = [1.0, 1.0, 1.0];

/// [`presentation_brightness`] with the three channels of the output's own primaries
/// multiplied by `tint` as well, in the same linear light (the night light,
/// [`white_gains`]). The identity when there is nothing to multiply by.
pub fn presentation(output: &OutputColorState, brightness: f32, tint: [f32; 3]) -> Conversion {
    if brightness == 1.0 && tint == NO_TINT {
        return Conversion::IDENTITY;
    }
    let (tf, power) = match output.description.transfer {
        TransferFunction::Pq => (TfId::Pq, 1.0),
        TransferFunction::ExtLinear => (TfId::Linear, 1.0),
        TransferFunction::Srgb | TransferFunction::ExtSrgb => (TfId::from_sdr_transfer(output.sdr_transfer), 1.0),
        // The display's own curve (an ICC profile's).
        other => TfId::from_transfer(other),
    };
    Conversion {
        src_tf: tf,
        src_power: power,
        dst_tf: tf,
        dst_power: power,
        src_scale: brightness,
        matrix: [tint[0], 0.0, 0.0, 0.0, tint[1], 0.0, 0.0, 0.0, tint[2]],
        identity: false,
        ..Conversion::IDENTITY
    }
}

/// [`presentation`] of a picture that was composed in `source` and not in the output's own
/// encoding (the linear working state of `[general] linear_blending`): the conversion that
/// shows it, with the same multiplication of the output's linear light on the way, after the
/// primaries and just before the encode. Composed in the output's encoding it is
/// [`presentation`] itself, and with nothing to multiply by it is [`conversion`].
pub fn presentation_from(source: &ImageDescription, output: &OutputColorState, brightness: f32, tint: [f32; 3]) -> Conversion {
    if output.is_passthrough(source) {
        return presentation(output, brightness, tint);
    }
    let mut shown = conversion(source, output);
    if brightness == 1.0 && tint == NO_TINT {
        return shown;
    }
    shown.dst_scale *= brightness;
    shown.matrix = mul3(&[tint[0], 0.0, 0.0, 0.0, tint[1], 0.0, 0.0, 0.0, tint[2]], &shown.matrix);
    shown
}

/// The colour temperature at which nothing is tinted: daylight, the white of every display
/// Skarn drives.
pub const NEUTRAL_KELVIN: f32 = 6500.0;
/// The warmest a display is made: a candle. Below it the locus formula no longer holds.
pub const MIN_KELVIN: f32 = 1700.0;

/// The CIE xy chromaticity of a black body at `kelvin` (Kim et al.'s cubic fit of the
/// Planckian locus, good from 1667 K to 25000 K, which the argument is held within).
pub fn blackbody_xy(kelvin: f32) -> (f32, f32) {
    let t = f64::from(kelvin.clamp(1667.0, 25000.0));
    let x = if t <= 4000.0 {
        -0.266_123_9e9 / (t * t * t) - 0.234_358_9e6 / (t * t) + 0.877_695_6e3 / t + 0.179_910
    } else {
        -3.025_846_9e9 / (t * t * t) + 2.107_037_9e6 / (t * t) + 0.222_634_7e3 / t + 0.240_390
    };
    let y = if t <= 2222.0 {
        -1.106_381_4 * x * x * x - 1.348_110_20 * x * x + 2.185_558_32 * x - 0.202_196_83
    } else if t <= 4000.0 {
        -0.954_947_6 * x * x * x - 1.374_185_93 * x * x + 2.091_370_15 * x - 0.167_488_67
    } else {
        3.081_758_0 * x * x * x - 5.873_386_70 * x * x + 3.751_129_97 * x - 0.370_014_83
    };
    (x as f32, y as f32)
}

/// What the three channels of a display with `primaries` are multiplied by, in linear light,
/// for its white to be that of a black body at `kelvin` rather than at [`NEUTRAL_KELVIN`]: the
/// night light's tint. Nothing is ever made brighter (the largest gain is 1), [`NO_TINT`] at
/// and above the neutral temperature.
pub fn white_gains(kelvin: f32, primaries: &Primaries) -> [f32; 3] {
    if !kelvin.is_finite() || kelvin >= NEUTRAL_KELVIN {
        return NO_TINT;
    }
    let Some(from_xyz) = inverse3(&rgb_to_xyz(primaries)) else {
        return NO_TINT;
    };
    let rgb_of = |kelvin: f32| {
        let (x, y) = blackbody_xy(kelvin);
        mul_vec(&from_xyz, &[x / y, 1.0, (1.0 - x - y) / y])
    };
    let (warm, neutral) = (rgb_of(kelvin.max(MIN_KELVIN)), rgb_of(NEUTRAL_KELVIN));
    let relative = [0, 1, 2].map(|i| if neutral[i] > 0.0 { (warm[i] / neutral[i]).max(0.0) } else { 0.0 });
    let most = relative.into_iter().fold(0.0_f32, f32::max);
    if most > 0.0 && most.is_finite() {
        relative.map(|gain| gain / most)
    } else {
        NO_TINT
    }
}

/// Applies `conversion` to one premultiplied RGBA pixel on the CPU (reference path).
///
/// `rgba` is in the source encoding with premultiplied alpha; the result is in the output
/// encoding with premultiplied alpha, unclamped. This is exactly what `shaders/color.glsl`
/// computes: unpremultiply (pixels with zero alpha are converted as they are), clamp to
/// `[0, 1]` for bounded curves, decode, scale to cd/m², roll off (when `tone` is set), matrix,
/// scale for the output, encode, re-premultiply.
pub fn convert_pixel(conversion: &Conversion, rgba: [f32; 4]) -> [f32; 4] {
    if conversion.identity {
        return rgba;
    }
    let a = rgba[3];
    let has_alpha = a > 0.0;
    let mut rgb = if has_alpha {
        [rgba[0] / a, rgba[1] / a, rgba[2] / a]
    } else {
        [rgba[0], rgba[1], rgba[2]]
    };
    if conversion.src_clamp {
        for v in &mut rgb {
            *v = v.clamp(0.0, 1.0);
        }
    }
    rgb = decode_rgb(conversion.src_tf, conversion.src_power, rgb);
    for v in &mut rgb {
        *v *= conversion.src_scale;
    }
    if let Some(tone) = conversion.tone {
        rgb = tone.map_rgb(rgb);
    }
    rgb = mul_vec(&conversion.matrix, &rgb);
    for v in &mut rgb {
        *v *= conversion.dst_scale;
    }
    rgb = encode_rgb(conversion.dst_tf, conversion.dst_power, rgb);
    if has_alpha {
        [rgb[0] * a, rgb[1] * a, rgb[2] * a, a]
    } else {
        [rgb[0], rgb[1], rgb[2], a]
    }
}

/// Converts an 8-bit premultiplied `ARGB8888` (BGRA in memory) sRGB image to `output`'s
/// encoding, quantised back to 8 bits. Used for the hardware cursor image on HDR outputs.
///
/// The bytes are returned unchanged when the output is sRGB (passthrough). A trailing partial
/// pixel, if any, is copied as is.
pub fn convert_argb8888(pixels: &[u8], output: &OutputColorState) -> Vec<u8> {
    let conversion = conversion(&ImageDescription::SDR_SRGB, output);
    if conversion.identity {
        return pixels.to_vec();
    }
    let decode = |b: u8| f32::from(b) / 255.0;
    let quantise = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    let mut out = Vec::with_capacity(pixels.len());
    let chunks = pixels.chunks_exact(4);
    let remainder = chunks.remainder();
    for px in chunks {
        let rgba = [decode(px[2]), decode(px[1]), decode(px[0]), decode(px[3])];
        let c = convert_pixel(&conversion, rgba);
        out.extend_from_slice(&[quantise(c[2]), quantise(c[1]), quantise(c[0]), quantise(c[3])]);
    }
    out.extend_from_slice(remainder);
    out
}

// ---- transfer functions -----------------------------------------------------------------

/// sRGB piecewise EOTF on `[0, 1]`, mirrored for negative values and extended above 1.0 by
/// the power segment (the extended sRGB / scRGB convention).
fn srgb_eotf_ext(v: f32) -> f32 {
    let a = v.abs();
    let lin = if a <= 0.04045 {
        a / 12.92
    } else {
        ((a + 0.055) / 1.055).powf(2.4)
    };
    lin.copysign(v)
}

/// Inverse of [`srgb_eotf_ext`].
fn srgb_inverse_eotf_ext(v: f32) -> f32 {
    let a = v.abs();
    let enc = if a <= 0.003_130_8 {
        a * 12.92
    } else {
        1.055 * a.powf(1.0 / 2.4) - 0.055
    };
    enc.copysign(v)
}

/// Sign-preserving power curve: `sign(v) * |v|^p`.
fn power_eotf_ext(v: f32, p: f32) -> f32 {
    v.abs().powf(p).copysign(v)
}

/// Inverse of [`power_eotf_ext`].
fn power_inverse_eotf_ext(v: f32, p: f32) -> f32 {
    v.abs().powf(1.0 / p).copysign(v)
}

/// SMPTE ST 2084 EOTF: encoded `[0, 1]` to luminance relative to 10000 cd/m².
fn pq_eotf(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    let vp = v.powf(1.0 / PQ_M2);
    let num = (vp - PQ_C1).max(0.0);
    let den = PQ_C2 - PQ_C3 * vp;
    (num / den).powf(1.0 / PQ_M1)
}

/// SMPTE ST 2084 inverse EOTF: luminance relative to 10000 cd/m² (`[0, 1]`) to encoded.
fn pq_inverse_eotf(y: f32) -> f32 {
    let y = y.clamp(0.0, 1.0);
    let yp = y.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * yp) / (1.0 + PQ_C3 * yp)).powf(PQ_M2)
}

/// BT.2100 HLG inverse OETF: signal `[0, 1]` to scene-linear `[0, 1]`.
fn hlg_inverse_oetf(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.5 {
        v * v / 3.0
    } else {
        (((v - HLG_C) / HLG_A).exp() + HLG_B) / 12.0
    }
}

/// BT.2100 HLG OETF: scene-linear `[0, 1]` to signal.
fn hlg_oetf(e: f32) -> f32 {
    let e = e.clamp(0.0, 1.0);
    if e <= 1.0 / 12.0 {
        (3.0 * e).sqrt()
    } else {
        HLG_A * (12.0 * e - HLG_B).ln() + HLG_C
    }
}

/// HLG EOTF for an achromatic value: inverse OETF followed by the OOTF (`Y^gamma`), relative
/// to the peak `gamma` belongs to. Colour pixels use the luminance-based OOTF in
/// [`decode_rgb`].
fn hlg_eotf_gamma(v: f32, gamma: f32) -> f32 {
    hlg_inverse_oetf(v).powf(gamma)
}

/// [`hlg_eotf_gamma`] with the nominal 1000 cd/m² system gamma.
fn hlg_eotf(v: f32) -> f32 {
    hlg_eotf_gamma(v, HLG_GAMMA)
}

/// Inverse of [`hlg_eotf`].
fn hlg_inverse_eotf(y: f32) -> f32 {
    hlg_oetf(y.clamp(0.0, 1.0).powf(1.0 / HLG_GAMMA))
}

/// Electro-optical transfer: encoded value to linear (relative to the curve's own white).
///
/// The bounded curves (sRGB, PQ, HLG) clamp their input to `[0, 1]`; `ExtSrgb` and the power
/// curves are sign-preserving and unbounded; `ExtLinear` is the identity.
pub fn eotf(tf: TransferFunction, v: f32) -> f32 {
    match tf {
        TransferFunction::Srgb => srgb_eotf_ext(v.clamp(0.0, 1.0)),
        TransferFunction::ExtSrgb => srgb_eotf_ext(v),
        TransferFunction::Gamma22 => power_eotf_ext(v, 2.2),
        TransferFunction::Gamma28 => power_eotf_ext(v, 2.8),
        TransferFunction::Bt1886 => power_eotf_ext(v, 2.4),
        TransferFunction::ExtLinear => v,
        TransferFunction::Pq => pq_eotf(v),
        TransferFunction::Hlg => hlg_eotf(v),
        TransferFunction::Power(p) => power_eotf_ext(v, sane_power(p)),
    }
}

/// Inverse EOTF: linear (relative) to encoded value.
pub fn inverse_eotf(tf: TransferFunction, v: f32) -> f32 {
    match tf {
        TransferFunction::Srgb => srgb_inverse_eotf_ext(v.clamp(0.0, 1.0)),
        TransferFunction::ExtSrgb => srgb_inverse_eotf_ext(v),
        TransferFunction::Gamma22 => power_inverse_eotf_ext(v, 2.2),
        TransferFunction::Gamma28 => power_inverse_eotf_ext(v, 2.8),
        TransferFunction::Bt1886 => power_inverse_eotf_ext(v, 2.4),
        TransferFunction::ExtLinear => v,
        TransferFunction::Pq => pq_inverse_eotf(v),
        TransferFunction::Hlg => hlg_inverse_eotf(v),
        TransferFunction::Power(p) => power_inverse_eotf_ext(v, sane_power(p)),
    }
}

/// Decodes one channel with a shader curve identifier (`shaders/color.glsl`: `decode1`).
/// `power` is the exponent of `TfId::Power` and the OOTF system gamma of `TfId::Hlg`.
pub fn decode_channel(tf: TfId, power: f32, v: f32) -> f32 {
    match tf {
        TfId::Identity | TfId::Linear => v,
        TfId::Srgb => srgb_eotf_ext(v),
        TfId::Gamma22 => power_eotf_ext(v, 2.2),
        TfId::Gamma28 => power_eotf_ext(v, 2.8),
        TfId::Bt1886 => power_eotf_ext(v, 2.4),
        TfId::Pq => pq_eotf(v),
        TfId::Hlg => hlg_eotf_gamma(v, power),
        TfId::Power => power_eotf_ext(v, power),
    }
}

/// Encodes one channel with a shader curve identifier (`shaders/color.glsl`: `encode1`).
/// Every curve except `Linear` clips to `[0, 1]` first. `power` is the exponent of
/// `TfId::Power`.
pub fn encode_channel(tf: TfId, power: f32, v: f32) -> f32 {
    match tf {
        TfId::Identity | TfId::Linear => v,
        TfId::Srgb => srgb_inverse_eotf_ext(v.clamp(0.0, 1.0)),
        TfId::Gamma22 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.2),
        TfId::Gamma28 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.8),
        TfId::Bt1886 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.4),
        TfId::Pq => pq_inverse_eotf(v),
        TfId::Hlg => hlg_inverse_eotf(v),
        TfId::Power => power_inverse_eotf_ext(v.clamp(0.0, 1.0), sane_power(power)),
    }
}

/// Decodes an RGB triple to linear light relative to the curve's peak (`color.glsl`:
/// `decode`). HLG applies the BT.2100 OOTF with the pixel's luminance,
/// `Y_s^(gamma - 1) * rgb_s`, where `gamma` is the system gamma passed as `power`.
pub fn decode_rgb(tf: TfId, power: f32, rgb: [f32; 3]) -> [f32; 3] {
    if tf == TfId::Hlg {
        let s = [hlg_inverse_oetf(rgb[0]), hlg_inverse_oetf(rgb[1]), hlg_inverse_oetf(rgb[2])];
        let ys = (HLG_LUMA[0] * s[0] + HLG_LUMA[1] * s[1] + HLG_LUMA[2] * s[2]).max(0.0);
        let gain = ys.powf(power - 1.0);
        return [s[0] * gain, s[1] * gain, s[2] * gain];
    }
    [
        decode_channel(tf, power, rgb[0]),
        decode_channel(tf, power, rgb[1]),
        decode_channel(tf, power, rgb[2]),
    ]
}

/// Encodes a linear RGB triple (relative to the curve's peak) per channel (`color.glsl`:
/// `encode`).
pub fn encode_rgb(tf: TfId, power: f32, rgb: [f32; 3]) -> [f32; 3] {
    [
        encode_channel(tf, power, rgb[0]),
        encode_channel(tf, power, rgb[1]),
        encode_channel(tf, power, rgb[2]),
    ]
}

// ---- matrices ---------------------------------------------------------------------------

/// XYZ of a white point with `Y = 1` (`None` for a degenerate chromaticity).
fn white_xyz(white: Chromaticity) -> Option<[f32; 3]> {
    if !(white.y.is_finite() && white.y > 0.0 && white.x.is_finite()) {
        return None;
    }
    Some([white.x / white.y, 1.0, (1.0 - white.x - white.y) / white.y])
}

/// RGB-to-XYZ matrix (row-major) for `primaries`, normalised so that RGB (1,1,1) maps to the
/// white point with Y = 1. Degenerate primaries yield the identity.
pub fn rgb_to_xyz(primaries: &Primaries) -> [f32; 9] {
    // Columns are the (unnormalised) XYZ directions of the primaries; scaling a column is
    // absorbed by the solve below, which is what keeps `y = 0` primaries (CIE XYZ) usable.
    let column = |c: Chromaticity| [c.x, c.y, 1.0 - c.x - c.y];
    let r = column(primaries.red);
    let g = column(primaries.green);
    let b = column(primaries.blue);
    let m = [r[0], g[0], b[0], r[1], g[1], b[1], r[2], g[2], b[2]];
    let (Some(white), Some(inv)) = (white_xyz(primaries.white), inverse3(&m)) else {
        return IDENTITY3;
    };
    let s = mul_vec(&inv, &white);
    [
        m[0] * s[0],
        m[1] * s[1],
        m[2] * s[2],
        m[3] * s[0],
        m[4] * s[1],
        m[5] * s[2],
        m[6] * s[0],
        m[7] * s[1],
        m[8] * s[2],
    ]
}

/// Bradford chromatic adaptation matrix (row-major, XYZ to XYZ) from `src` to `dst` white.
/// The identity when the white points are equal or degenerate.
pub fn adaptation(src: Chromaticity, dst: Chromaticity) -> [f32; 9] {
    if src == dst {
        return IDENTITY3;
    }
    let (Some(ws), Some(wd), Some(inv)) = (white_xyz(src), white_xyz(dst), inverse3(&BRADFORD)) else {
        return IDENTITY3;
    };
    let cs = mul_vec(&BRADFORD, &ws);
    let cd = mul_vec(&BRADFORD, &wd);
    if cs.contains(&0.0) {
        return IDENTITY3;
    }
    let scale = [
        cd[0] / cs[0],
        0.0,
        0.0,
        0.0,
        cd[1] / cs[1],
        0.0,
        0.0,
        0.0,
        cd[2] / cs[2],
    ];
    mul3(&inv, &mul3(&scale, &BRADFORD))
}

/// Source-primaries to destination-primaries matrix (row-major), with a Bradford chromatic
/// adaptation when the white points differ. Exactly the identity for equal primaries.
pub fn primaries_matrix(src: &Primaries, dst: &Primaries) -> [f32; 9] {
    if src == dst {
        return IDENTITY3;
    }
    let Some(from_xyz) = inverse3(&rgb_to_xyz(dst)) else {
        return IDENTITY3;
    };
    let adapt = adaptation(src.white, dst.white);
    mul3(&from_xyz, &mul3(&adapt, &rgb_to_xyz(src)))
}

/// Multiplies two row-major 3x3 matrices.
pub fn mul3(a: &[f32; 9], b: &[f32; 9]) -> [f32; 9] {
    let mut out = [0.0f32; 9];
    for r in 0..3 {
        for c in 0..3 {
            out[r * 3 + c] = a[r * 3] * b[c] + a[r * 3 + 1] * b[3 + c] + a[r * 3 + 2] * b[6 + c];
        }
    }
    out
}

/// Multiplies a row-major 3x3 matrix with a column vector.
pub fn mul_vec(m: &[f32; 9], v: &[f32; 3]) -> [f32; 3] {
    [
        m[0] * v[0] + m[1] * v[1] + m[2] * v[2],
        m[3] * v[0] + m[4] * v[1] + m[5] * v[2],
        m[6] * v[0] + m[7] * v[1] + m[8] * v[2],
    ]
}

/// Inverts a row-major 3x3 matrix (`None` if singular).
pub fn inverse3(m: &[f32; 9]) -> Option<[f32; 9]> {
    let (a, b, c, d, e, f, g, h, i) = (m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7], m[8]);
    let c00 = e * i - f * h;
    let c01 = -(d * i - f * g);
    let c02 = d * h - e * g;
    let det = a * c00 + b * c01 + c * c02;
    if !det.is_finite() || det.abs() < 1e-12 {
        return None;
    }
    let inv_det = 1.0 / det;
    Some([
        c00 * inv_det,
        -(b * i - c * h) * inv_det,
        (b * f - c * e) * inv_det,
        c01 * inv_det,
        (a * i - c * g) * inv_det,
        -(a * f - c * d) * inv_det,
        c02 * inv_det,
        -(a * h - b * g) * inv_det,
        (a * e - b * d) * inv_det,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::MasteringDisplay;

    fn close(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() <= tol
    }

    fn assert_matrix(actual: &[f32; 9], expected: &[f32; 9], tol: f32) {
        for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
            assert!(close(*a, *e, tol), "element {i}: got {a}, expected {e} (tolerance {tol})\n{actual:?}");
        }
    }

    fn hdr_output() -> OutputColorState {
        OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)
    }

    #[test]
    fn display_brightness_is_one_final_linear_multiplier_with_unchanged_alpha() {
        for state in [OutputColorState::SDR, OutputColorState { sdr_transfer: SdrTransfer::Srgb, ..OutputColorState::SDR }, OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)] {
            assert_eq!(presentation_brightness(&state, 1.0), Conversion::IDENTITY);
            for brightness in [0.05, 0.2, 0.5, 0.9] {
                let conv = presentation_brightness(&state, brightness);
                for value in [0.0, 0.1, 0.4, 0.8, 1.0] {
                    let px = convert_pixel(&conv, [value, value * 0.5, value * 0.25, 1.0]);
                    let expected = decode_channel(conv.src_tf, 1.0, value) * brightness;
                    let actual = decode_channel(conv.dst_tf, 1.0, px[0]);
                    assert!((actual - expected).abs() < 1e-4, "{actual} {expected}");
                    assert_eq!(px[3], 1.0);
                    let translucent = convert_pixel(&conv, [value * 0.5; 4]);
                    assert_eq!(translucent[3], value * 0.5);
                }
            }
        }
    }

    /// The night light's tint: gains that make the display's white a black body's at the
    /// temperature asked for, and that never make anything brighter.
    #[test]
    fn the_night_lights_tint_makes_white_a_black_bodys() {
        // The locus itself, against the published chromaticities.
        for (kelvin, x, y) in [(2000.0, 0.5267, 0.4133), (3000.0, 0.4369, 0.4041), (4000.0, 0.3805, 0.3768), (6500.0, 0.3135, 0.3237)] {
            let (got_x, got_y) = blackbody_xy(kelvin);
            assert!(close(got_x, x, 2e-3) && close(got_y, y, 2e-3), "{kelvin} K: {got_x} {got_y}");
        }
        for primaries in [Primaries::SRGB, Primaries::BT2020, Primaries::DISPLAY_P3] {
            // Daylight and anything colder (or not a temperature at all): nothing.
            for kelvin in [6500.0, 7000.0, 25000.0, f32::INFINITY, f32::NAN] {
                assert_eq!(white_gains(kelvin, &primaries), NO_TINT, "{kelvin}");
            }
            let mut last = NO_TINT;
            for kelvin in [6000.0, 5000.0, 4000.0, 3000.0, 2500.0] {
                let gains = white_gains(kelvin, &primaries);
                // Red stays; green goes, blue more; and more of both the warmer it is.
                assert_eq!(gains[0], 1.0, "{kelvin}");
                assert!(gains[2] > 0.0 && gains[2] < gains[1] && gains[1] < 1.0, "{kelvin}: {gains:?}");
                assert!(gains[1] < last[1] || last == NO_TINT, "{kelvin}: {gains:?}");
                assert!(gains[2] < last[2] || last == NO_TINT, "{kelvin}: {gains:?}");
                last = gains;
                // What the display shows for white is the black body's colour, as near as its
                // own white (D65) is to the locus.
                let xyz = mul_vec(&rgb_to_xyz(&primaries), &gains);
                let sum = xyz[0] + xyz[1] + xyz[2];
                let (x, y) = blackbody_xy(kelvin);
                assert!(close(xyz[0] / sum, x, 6e-3) && close(xyz[1] / sum, y, 6e-3), "{kelvin}: {xyz:?}");
            }
            // Under the model's reach it is held at its warmest; a channel a display cannot
            // take that far stops at nothing rather than going negative.
            assert_eq!(white_gains(500.0, &primaries), white_gains(MIN_KELVIN, &primaries));
            assert!(white_gains(MIN_KELVIN, &primaries).iter().all(|gain| (0.0..=1.0).contains(gain)));
        }
        // sRGB at 4000 K, worked by hand.
        let gains = white_gains(4000.0, &Primaries::SRGB);
        assert!(close(gains[1], 0.692, 2e-3) && close(gains[2], 0.380, 2e-3), "{gains:?}");
        // The same white on a wider gamut takes less away.
        let wide = white_gains(4000.0, &Primaries::BT2020);
        assert!(wide[1] > gains[1] && wide[2] > gains[2], "{wide:?}");
    }

    /// The final display resolve with a tint: each channel multiplied in linear light, in the
    /// display's own encoding, with the brightness and without touching alpha.
    #[test]
    fn the_night_light_is_a_gain_for_each_channel_in_linear_light() {
        for state in [OutputColorState::SDR, OutputColorState { sdr_transfer: SdrTransfer::Srgb, ..OutputColorState::SDR }, hdr_output()] {
            assert_eq!(presentation(&state, 1.0, NO_TINT), Conversion::IDENTITY);
            let tint = white_gains(3000.0, &state.description.primaries);
            for brightness in [1.0, 0.5] {
                let conv = presentation(&state, brightness, tint);
                assert!(!conv.is_identity());
                assert_eq!(conv.src_tf, conv.dst_tf);
                for value in [0.0, 0.1, 0.4, 0.8, 1.0] {
                    let px = convert_pixel(&conv, [value, value, value, 1.0]);
                    for channel in 0..3 {
                        let expected = decode_channel(conv.src_tf, 1.0, value) * brightness * tint[channel];
                        let actual = decode_channel(conv.dst_tf, 1.0, px[channel]);
                        assert!((actual - expected).abs() < 1e-4, "{actual} {expected}");
                    }
                    assert_eq!(px[3], 1.0);
                    assert_eq!(convert_pixel(&conv, [value * 0.5; 4])[3], value * 0.5);
                }
            }
            // Without a tint it is the brightness alone, bit for bit.
            assert_eq!(presentation(&state, 0.5, NO_TINT), presentation_brightness(&state, 0.5));
        }
    }

    /// `[general] linear_blending`: a picture composed in an output's linear working state is
    /// shown through one conversion, which is the output's encode and nothing else, so SDR
    /// content that went through the working state ends where it ends without it; and the
    /// final display resolve of such a picture is the one of a picture in the output's own
    /// encoding, the same multiplication of the same light.
    #[test]
    fn a_picture_composed_in_linear_light_is_shown_and_resolved_as_one_in_the_output_s_encoding() {
        use crate::render::blur::working_state;

        let profiled = OutputColorState {
            description: ImageDescription {
                transfer: TransferFunction::Power(2.35),
                primaries: Primaries::DISPLAY_P3,
                ..ImageDescription::SDR_SRGB
            },
            ..OutputColorState::SDR
        };
        let vivid = OutputColorState {
            sdr_saturation: 1.4,
            sdr_white: 280.0,
            ..hdr_output()
        };
        let piecewise = OutputColorState {
            sdr_transfer: SdrTransfer::Srgb,
            ..OutputColorState::SDR
        };
        for state in [OutputColorState::SDR, piecewise, profiled, hdr_output(), vivid] {
            let working = working_state(&state);
            // Composed in the output's own encoding: the resolve is the one it always was.
            let tint = white_gains(3400.0, &state.description.primaries);
            assert_eq!(presentation_from(&state.description, &state, 0.6, tint), presentation(&state, 0.6, tint));
            assert_eq!(presentation_from(&state.description, &state, 1.0, NO_TINT), Conversion::IDENTITY);
            // Composed in linear light with nothing to resolve: the conversion that shows it.
            let shows = conversion(&working.description, &state);
            assert_eq!(presentation_from(&working.description, &state, 1.0, NO_TINT), shows);
            assert!(!shows.is_identity() && shows.tone.is_none());

            let into = conversion(&ImageDescription::SDR_SRGB, &working);
            let direct = conversion(&ImageDescription::SDR_SRGB, &state);
            let resolve = presentation(&state, 0.6, tint);
            let resolve_from = presentation_from(&working.description, &state, 0.6, tint);
            for rgb in [[0.0, 0.0, 0.0], [1.0, 1.0, 1.0], [0.1, 0.1, 0.12], [0.9, 0.2, 0.05], [0.3, 0.7, 0.5]] {
                let pixel = [rgb[0], rgb[1], rgb[2], 1.0];
                // Through the working state and out of it: where the content ends directly.
                let composed = convert_pixel(&into, pixel);
                let shown = convert_pixel(&shows, composed);
                let as_ever = convert_pixel(&direct, pixel);
                for channel in 0..3 {
                    assert!((shown[channel] - as_ever[channel]).abs() < 2e-4, "{rgb:?}: {shown:?} {as_ever:?}");
                }
                // And the resolve of the picture in linear light is the resolve of that.
                let resolved = convert_pixel(&resolve_from, composed);
                let as_ever = convert_pixel(&resolve, as_ever);
                for channel in 0..3 {
                    assert!((resolved[channel] - as_ever[channel]).abs() < 2e-4, "{rgb:?}: {resolved:?} {as_ever:?}");
                }
            }
        }
    }

    #[test]
    fn srgb_round_trip_and_anchors() {
        for i in 0..=200 {
            let v = i as f32 / 200.0;
            let lin = eotf(TransferFunction::Srgb, v);
            assert!(close(inverse_eotf(TransferFunction::Srgb, lin), v, 1e-5), "v = {v}");
        }
        assert_eq!(eotf(TransferFunction::Srgb, 0.0), 0.0);
        assert!(close(eotf(TransferFunction::Srgb, 1.0), 1.0, 1e-6));
        // 50% sRGB is about 21.4% linear.
        assert!(close(eotf(TransferFunction::Srgb, 0.5), 0.214_04, 1e-4));
        // Extended sRGB is odd-symmetric and continues above 1.
        assert!(close(eotf(TransferFunction::ExtSrgb, -0.5), -0.214_04, 1e-4));
        assert!(eotf(TransferFunction::ExtSrgb, 2.0) > 4.0);
        assert!(close(inverse_eotf(TransferFunction::ExtSrgb, eotf(TransferFunction::ExtSrgb, 1.7)), 1.7, 1e-5));
        // The bounded sRGB curve clips.
        assert!(close(eotf(TransferFunction::Srgb, 2.0), 1.0, 1e-6));
    }

    #[test]
    fn pq_round_trip_and_anchors() {
        for i in 0..=100 {
            let v = i as f32 / 100.0;
            let lin = eotf(TransferFunction::Pq, v);
            assert!(close(inverse_eotf(TransferFunction::Pq, lin), v, 2e-4), "v = {v}");
        }
        assert_eq!(eotf(TransferFunction::Pq, 0.0), 0.0);
        assert!(close(eotf(TransferFunction::Pq, 1.0), 1.0, 1e-5));
        // BT.2408: SDR reference white (203 cd/m²) is PQ 0.5807 (58%).
        assert!(close(inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0), 0.5807, 5e-4));
        // 100 cd/m² is PQ 0.5081.
        assert!(close(inverse_eotf(TransferFunction::Pq, 0.01), 0.5081, 5e-4));
        assert!(close(eotf(TransferFunction::Pq, 0.5807) * 10000.0, 203.0, 1.0));
    }

    #[test]
    fn hlg_round_trip_and_anchors() {
        for i in 0..=100 {
            let v = i as f32 / 100.0;
            let lin = eotf(TransferFunction::Hlg, v);
            assert!(close(inverse_eotf(TransferFunction::Hlg, lin), v, 2e-4), "v = {v}");
        }
        assert_eq!(eotf(TransferFunction::Hlg, 0.0), 0.0);
        assert!(close(eotf(TransferFunction::Hlg, 1.0), 1.0, 1e-3));
        // BT.2408: HLG 75% is SDR reference white, 203 cd/m² on a 1000 cd/m² display.
        assert!(close(eotf(TransferFunction::Hlg, 0.75) * 1000.0, 203.0, 1.5));
        // The colour OOTF agrees with the scalar curve on the grey axis.
        let grey = decode_rgb(TfId::Hlg, HLG_GAMMA, [0.6, 0.6, 0.6]);
        let scalar = eotf(TransferFunction::Hlg, 0.6);
        for c in grey {
            assert!(close(c, scalar, 1e-5));
        }
    }

    #[test]
    fn power_curves() {
        assert!(close(eotf(TransferFunction::Gamma22, 0.5), 0.5f32.powf(2.2), 1e-6));
        assert!(close(eotf(TransferFunction::Gamma28, 0.5), 0.5f32.powf(2.8), 1e-6));
        assert!(close(eotf(TransferFunction::Bt1886, 0.5), 0.5f32.powf(2.4), 1e-6));
        assert!(close(eotf(TransferFunction::Power(3.0), 0.5), 0.125, 1e-6));
        assert!(close(inverse_eotf(TransferFunction::Power(3.0), 0.125), 0.5, 1e-6));
        assert_eq!(eotf(TransferFunction::ExtLinear, 7.5), 7.5);
        // Nonsense exponents degrade to linear instead of producing NaN.
        assert_eq!(eotf(TransferFunction::Power(f32::NAN), 0.5), 0.5);
        assert_eq!(eotf(TransferFunction::Power(-1.0), 0.5), 0.5);
    }

    #[test]
    fn rgb_to_xyz_srgb_matches_published_values() {
        let expected = [
            0.4124, 0.3576, 0.1805, //
            0.2126, 0.7152, 0.0722, //
            0.0193, 0.1192, 0.9505,
        ];
        assert_matrix(&rgb_to_xyz(&Primaries::SRGB), &expected, 1e-3);
        // White maps to the white point with Y = 1.
        let w = mul_vec(&rgb_to_xyz(&Primaries::BT2020), &[1.0, 1.0, 1.0]);
        assert!(close(w[1], 1.0, 1e-5));
        assert!(close(w[0] / (w[0] + w[1] + w[2]), 0.3127, 1e-4));
        // CIE XYZ "primaries" are the identity.
        assert_matrix(&rgb_to_xyz(&Primaries::CIE_XYZ), &IDENTITY3, 1e-6);
    }

    #[test]
    fn bt709_to_bt2020_matrix_matches_bt2087() {
        let expected = [
            0.6274, 0.3293, 0.0433, //
            0.0691, 0.9195, 0.0114, //
            0.0164, 0.0880, 0.8956,
        ];
        assert_matrix(&primaries_matrix(&Primaries::SRGB, &Primaries::BT2020), &expected, 1e-3);
        // The reverse matrix is the inverse.
        let back = primaries_matrix(&Primaries::BT2020, &Primaries::SRGB);
        assert_matrix(
            &mul3(&back, &primaries_matrix(&Primaries::SRGB, &Primaries::BT2020)),
            &IDENTITY3,
            1e-5,
        );
        // Equal primaries are exactly the identity.
        assert_eq!(primaries_matrix(&Primaries::BT2020, &Primaries::BT2020), IDENTITY3);
    }

    #[test]
    fn bradford_adaptation_maps_white_to_white() {
        // DCI-P3 (theatre white) to Display P3 (D65): the source white must become (1, 1, 1).
        let m = primaries_matrix(&Primaries::DCI_P3, &Primaries::DISPLAY_P3);
        let w = mul_vec(&m, &[1.0, 1.0, 1.0]);
        for c in w {
            assert!(close(c, 1.0, 1e-4), "{w:?}");
        }
        assert_eq!(adaptation(Primaries::SRGB.white, Primaries::BT2020.white), IDENTITY3);
        // Round trip of the adaptation itself.
        let there = adaptation(Primaries::DCI_P3.white, Primaries::SRGB.white);
        let back = adaptation(Primaries::SRGB.white, Primaries::DCI_P3.white);
        assert_matrix(&mul3(&back, &there), &IDENTITY3, 1e-5);
    }

    #[test]
    fn inverse3_handles_singular_matrices() {
        assert!(inverse3(&[1.0, 2.0, 3.0, 2.0, 4.0, 6.0, 0.0, 1.0, 0.0]).is_none());
        let m = [2.0, 0.0, 1.0, 1.0, 3.0, 0.0, 0.0, 1.0, 4.0];
        let inv = inverse3(&m).expect("invertible");
        assert_matrix(&mul3(&m, &inv), &IDENTITY3, 1e-6);
    }

    #[test]
    fn identity_detection() {
        assert!(conversion(&ImageDescription::SDR_SRGB, &OutputColorState::SDR).is_identity());
        assert!(conversion(&ImageDescription::HDR_PQ_BT2020, &hdr_output()).is_identity());
        assert!(!conversion(&ImageDescription::SDR_SRGB, &hdr_output()).is_identity());
        assert!(!conversion(&ImageDescription::HDR_PQ_BT2020, &OutputColorState::SDR).is_identity());
        // Luminance metadata does not change pixel values: still a passthrough.
        let mut pq = ImageDescription::HDR_PQ_BT2020;
        pq.luminance.reference_white = 100.0;
        pq.max_cll = Some(4000.0);
        assert!(conversion(&pq, &hdr_output()).is_identity());
        let mastered = OutputColorState::hdr(
            Some(MasteringDisplay {
                primaries: Primaries::BT2020,
                min_luminance: 0.0001,
                max_luminance: 1015.0,
            }),
            Some(1015.0),
            Some(265.0),
            203.0,
            SdrTransfer::Srgb,
        );
        assert!(conversion(&ImageDescription::HDR_PQ_BT2020, &mastered).is_identity());
        // A different curve or different primaries is not.
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        assert!(!conversion(&hlg, &hdr_output()).is_identity());
        let mut p3 = ImageDescription::HDR_PQ_BT2020;
        p3.primaries = Primaries::DISPLAY_P3;
        assert!(!conversion(&p3, &hdr_output()).is_identity());
        // The identity conversion leaves pixels alone bit for bit.
        let px = [0.123, 0.456, 0.789, 0.5];
        assert_eq!(convert_pixel(&Conversion::IDENTITY, px), px);
    }

    #[test]
    fn sdr_on_hdr_maps_white_and_black() {
        let output = hdr_output();
        let conv = conversion(&ImageDescription::SDR_SRGB, &output);
        assert_eq!(conv.src_tf, TfId::Gamma22);
        assert_eq!(conv.dst_tf, TfId::Pq);
        assert!(close(conv.src_scale, 203.0, 1e-6));
        assert!(close(conv.dst_scale, 1.0 / 10000.0, 1e-9));
        let white = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
        for c in &white[..3] {
            assert!(close(*c, expected, 1e-4), "{white:?}");
        }
        assert!(close(white[3], 1.0, 0.0));
        // PQ black is the formula's `c1^m2` (about 7e-7), which vanishes in any quantisation.
        let black = convert_pixel(&conv, [0.0, 0.0, 0.0, 1.0]);
        for c in &black[..3] {
            assert!(close(*c, 0.0, 1e-5), "{black:?}");
        }
        assert_eq!(black[3], 1.0);
        // 50% grey through gamma 2.2 then PQ.
        let grey = convert_pixel(&conv, [0.5, 0.5, 0.5, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, 0.5f32.powf(2.2) * 203.0 / 10000.0);
        assert!(close(grey[0], expected, 1e-4));
        // The sRGB decode option uses the piecewise curve instead.
        let srgb_output = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Srgb);
        let conv = conversion(&ImageDescription::SDR_SRGB, &srgb_output);
        assert_eq!(conv.src_tf, TfId::Srgb);
        let grey = convert_pixel(&conv, [0.5, 0.5, 0.5, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, eotf(TransferFunction::Srgb, 0.5) * 203.0 / 10000.0);
        assert!(close(grey[0], expected, 1e-4));
        // Pure red stays saturated but moves inside BT.2020.
        let red = convert_pixel(&conversion(&ImageDescription::SDR_SRGB, &output), [1.0, 0.0, 0.0, 1.0]);
        assert!(red[0] > red[1] && red[1] > red[2] && red[2] > 0.0, "{red:?}");
    }

    #[test]
    fn premultiplied_alpha_is_handled() {
        let conv = conversion(&ImageDescription::SDR_SRGB, &hdr_output());
        let opaque = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        let half = convert_pixel(&conv, [0.5, 0.5, 0.5, 0.5]);
        for i in 0..3 {
            assert!(close(half[i], opaque[i] * 0.5, 1e-5), "{half:?} vs {opaque:?}");
        }
        assert_eq!(half[3], 0.5);
        // Zero alpha: nothing to unpremultiply, values are converted as they are.
        let zero = convert_pixel(&conv, [0.0, 0.0, 0.0, 0.0]);
        for c in &zero[..3] {
            assert!(close(*c, 0.0, 1e-5), "{zero:?}");
        }
        assert_eq!(zero[3], 0.0);
    }

    #[test]
    fn hdr_on_sdr_scales_and_clips() {
        let conv = conversion(&ImageDescription::HDR_PQ_BT2020, &OutputColorState::SDR);
        assert_eq!(conv.src_tf, TfId::Pq);
        assert_eq!(conv.dst_tf, TfId::Gamma22);
        let white = inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
        let out = convert_pixel(&conv, [white, white, white, 1.0]);
        for c in &out[..3] {
            assert!(close(*c, 1.0, 1e-3), "{out:?}");
        }
        let peak = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        assert_eq!(&peak[..3], &[1.0, 1.0, 1.0]);
        let grey_pq = inverse_eotf(TransferFunction::Pq, 0.5f32.powf(2.2) * 203.0 / 10000.0);
        let grey = convert_pixel(&conv, [grey_pq, grey_pq, grey_pq, 1.0]);
        assert!(close(grey[0], 0.5, 2e-3), "{grey:?}");
        // BT.2020 red is outside sRGB: the negative components clip to zero.
        let red = convert_pixel(&conv, [white, 0.0, 0.0, 1.0]);
        assert!(close(red[0], 1.0, 1e-3) && red[1] == 0.0 && red[2] == 0.0, "{red:?}");
    }

    #[test]
    fn hlg_source_uses_its_peak_luminance() {
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        let conv = conversion(&hlg, &hdr_output());
        assert_eq!(conv.src_tf, TfId::Hlg);
        assert!(close(conv.src_scale, 1000.0, 1e-6));
        // 1000 cd/m² is the nominal display: system gamma exactly 1.2.
        assert_eq!(conv.src_power, HLG_GAMMA);
        assert!(!conv.src_clamp);
        // HLG 75% is 203 cd/m², i.e. PQ 0.5807.
        let out = convert_pixel(&conv, [0.75, 0.75, 0.75, 1.0]);
        assert!(close(out[0], 0.5807, 2e-3), "{out:?}");
    }

    #[test]
    fn hlg_system_gamma_follows_the_peak() {
        assert_eq!(hlg_system_gamma(1000.0), 1.2);
        // BT.2100: gamma = 1.2 + 0.42 log10(Lw / 1000); 4000 cd/m² gives 1.4529.
        assert!(close(hlg_system_gamma(4000.0), 1.4529, 1e-4));
        assert!(close(hlg_system_gamma(2000.0), 1.3264, 1e-4));
        // Nonsense peaks fall back to the nominal display; tiny peaks never go below 1.
        assert_eq!(hlg_system_gamma(f32::NAN), 1.2);
        assert_eq!(hlg_system_gamma(0.0), 1.2);
        assert_eq!(hlg_system_gamma(1e-6), 1.0);

        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance {
            max: 4000.0,
            ..Luminance::HLG
        };
        let conv = conversion(&hlg, &hdr_output());
        let gamma = hlg_system_gamma(4000.0);
        assert_eq!(conv.src_power, gamma);
        assert!(close(conv.src_scale, 4000.0, 1e-6));
        // Grey: inverse OETF then Y^gamma, times the 4000 cd/m² peak, then PQ.
        let scene = hlg_inverse_oetf(0.75);
        let expected = inverse_eotf(TransferFunction::Pq, scene.powf(gamma) * 4000.0 / PQ_PEAK);
        let out = convert_pixel(&conv, [0.75, 0.75, 0.75, 1.0]);
        assert!(close(out[0], expected, 1e-4), "{out:?} vs {expected}");
        // The colour OOTF uses the same gamma: Y_s^(gamma - 1) gain.
        let colour = decode_rgb(TfId::Hlg, gamma, [0.75, 0.5, 0.25]);
        let s = [hlg_inverse_oetf(0.75), hlg_inverse_oetf(0.5), hlg_inverse_oetf(0.25)];
        let ys = HLG_LUMA[0] * s[0] + HLG_LUMA[1] * s[1] + HLG_LUMA[2] * s[2];
        for i in 0..3 {
            assert!(close(colour[i], s[i] * ys.powf(gamma - 1.0), 1e-6));
        }
        // Brighter peak, same signal: the 4000 cd/m² picture is brighter than the 1000 one
        // in absolute terms but its mid-tones are pushed down by the larger gamma.
        let nominal = hlg_inverse_oetf(0.75).powf(1.2) * 1000.0;
        assert!(scene.powf(gamma) * 4000.0 > nominal);
        assert!(scene.powf(gamma) < scene.powf(1.2));
    }

    #[test]
    fn hdr_on_sdr_uses_the_source_reference_white() {
        // A PQ description anchored at 100 cd/m²: PQ(100) becomes SDR white.
        let mut pq = ImageDescription::HDR_PQ_BT2020;
        pq.luminance.reference_white = 100.0;
        let conv = conversion(&pq, &OutputColorState::SDR);
        assert!(close(conv.dst_scale, 1.0 / 100.0, 1e-9));
        let white = inverse_eotf(TransferFunction::Pq, 100.0 / 10000.0);
        let out = convert_pixel(&conv, [white, white, white, 1.0]);
        for c in &out[..3] {
            assert!(close(*c, 1.0, 1e-3), "{out:?}");
        }
        // PQ(203) is brighter than that white: it clips.
        let bright = inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
        let out = convert_pixel(&conv, [bright, bright, bright, 1.0]);
        assert_eq!(&out[..3], &[1.0, 1.0, 1.0]);
        // The output's sdr_white is an HDR-mode knob: it does not move PQ content in SDR mode.
        let output = OutputColorState {
            sdr_white: 300.0,
            ..OutputColorState::SDR
        };
        let conv = conversion(&ImageDescription::HDR_PQ_BT2020, &output);
        assert!(close(conv.dst_scale, 1.0 / 203.0, 1e-9));
        let out = convert_pixel(&conv, [bright, bright, bright, 1.0]);
        for c in &out[..3] {
            assert!(close(*c, 1.0, 1e-3), "{out:?}");
        }
        // Same for HLG: HLG 75% (203 cd/m² on the nominal display) is SDR white.
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        let conv = conversion(&hlg, &output);
        assert!(close(conv.dst_scale, 1.0 / 203.0, 1e-9));
        let out = convert_pixel(&conv, [0.75, 0.75, 0.75, 1.0]);
        for c in &out[..3] {
            assert!(close(*c, 1.0, 5e-3), "{out:?}");
        }
        // A nonsensical reference white falls back to the protocol default.
        pq.luminance.reference_white = f32::NAN;
        assert!(close(conversion(&pq, &OutputColorState::SDR).dst_scale, 1.0 / 203.0, 1e-9));
    }

    #[test]
    fn ext_srgb_decodes_with_the_piecewise_curve() {
        let mut ext = ImageDescription::SDR_SRGB;
        ext.transfer = TransferFunction::ExtSrgb;
        // Gamma 2.2 is the configured SDR decode, but extended sRGB is defined by the
        // piecewise curve: 0.1 is 0.0100 linear, not 0.1^2.2 = 0.0063.
        let output = hdr_output();
        assert_eq!(output.sdr_transfer, SdrTransfer::Gamma22);
        let conv = conversion(&ext, &output);
        assert_eq!(conv.src_tf, TfId::Srgb);
        assert!(!conv.src_clamp);
        assert!(close(conv.src_scale, 203.0, 1e-6));
        assert!(close(decode_channel(conv.src_tf, conv.src_power, 0.1), 0.0100, 5e-5));
        let out = convert_pixel(&conv, [0.1, 0.1, 0.1, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, 0.010_023 * 203.0 / 10000.0);
        assert!(close(out[0], expected, 1e-4), "{out:?} vs {expected}");
        // The extended range is not clamped: 2.0 is brighter than white and negatives keep
        // their sign through the decode.
        let bright = convert_pixel(&conv, [2.0, 2.0, 2.0, 1.0]);
        let white = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        assert!(bright[0] > white[0], "{bright:?} vs {white:?}");
        // Plain sRGB does get the configured curve.
        let conv = conversion(&ImageDescription::SDR_SRGB, &output);
        assert_eq!(conv.src_tf, TfId::Gamma22);
        assert!(conv.src_clamp);
    }

    #[test]
    fn sdr_range_above_reference_white_is_scaled() {
        // Defaults: exactly sdr_white, so untagged SDR is unchanged.
        assert_eq!(sdr_range_scale(&Luminance::SDR), 1.0);
        assert_eq!(sdr_range_scale(&Luminance::BT1886), 1.0);
        assert_eq!(conversion(&ImageDescription::SDR_SRGB, &hdr_output()).src_scale, 203.0);
        // gamma 2.2 with max 400 / reference 80: encoded 1.0 is five times reference white.
        let bright = ImageDescription {
            transfer: TransferFunction::Gamma22,
            luminance: Luminance {
                min: 0.2,
                max: 400.0,
                reference_white: 80.0,
            },
            ..ImageDescription::SDR_SRGB
        };
        assert_eq!(sdr_range_scale(&bright.luminance), 5.0);
        let conv = conversion(&bright, &hdr_output());
        assert!(!conv.is_identity());
        assert_eq!(conv.src_tf, TfId::Gamma22);
        assert!(close(conv.src_scale, 203.0 * 5.0, 1e-3));
        let out = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, 1015.0 / 10000.0);
        assert!(close(out[0], expected, 1e-4), "{out:?}");
        // Reference white (0.2 linear) lands on SDR white.
        let ref_white = 0.2f32.powf(1.0 / 2.2);
        let out = convert_pixel(&conv, [ref_white, ref_white, ref_white, 1.0]);
        let expected = inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0);
        assert!(close(out[0], expected, 1e-3), "{out:?}");
        // On an SDR output the same source is not a passthrough either: reference white is
        // white and everything above clips.
        let conv = conversion(&bright, &OutputColorState::SDR);
        assert!(!conv.is_identity());
        let out = convert_pixel(&conv, [ref_white, ref_white, ref_white, 1.0]);
        assert!(close(out[0], 1.0, 1e-3), "{out:?}");
        assert_eq!(&convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0])[..3], &[1.0, 1.0, 1.0]);
        // Nonsense luminances degrade to the plain SDR scale.
        let nonsense = Luminance {
            min: 0.0,
            max: f32::INFINITY,
            reference_white: 0.0,
        };
        assert_eq!(sdr_range_scale(&nonsense), 1.0);
    }

    #[test]
    fn bounded_curves_clamp_their_input() {
        let output = hdr_output();
        let conv = conversion(&ImageDescription::SDR_SRGB, &output);
        assert!(conv.src_clamp);
        let white = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        // An untagged FP16 buffer with values above 1.0 looks like white, as it does on an
        // 8-bit SDR framebuffer; negatives are black.
        assert_eq!(convert_pixel(&conv, [1.5, 1.5, 1.5, 1.0]), white);
        assert_eq!(convert_pixel(&conv, [-0.5, -0.5, -0.5, 1.0]), convert_pixel(&conv, [0.0, 0.0, 0.0, 1.0]));
        // The clamp happens after unpremultiplying.
        let half = convert_pixel(&conv, [1.0, 1.0, 1.0, 0.5]);
        for i in 0..3 {
            assert!(close(half[i], white[i] * 0.5, 1e-5), "{half:?}");
        }
        for transfer in [
            TransferFunction::Gamma22,
            TransferFunction::Gamma28,
            TransferFunction::Bt1886,
            TransferFunction::Power(3.0),
        ] {
            let source = ImageDescription {
                transfer,
                ..ImageDescription::SDR_SRGB
            };
            assert!(conversion(&source, &output).src_clamp, "{transfer:?}");
        }
        for transfer in [TransferFunction::ExtSrgb, TransferFunction::ExtLinear] {
            let source = ImageDescription {
                transfer,
                ..ImageDescription::SDR_SRGB
            };
            let conv = conversion(&source, &output);
            assert!(!conv.src_clamp, "{transfer:?}");
            assert!(convert_pixel(&conv, [1.5, 1.5, 1.5, 1.0])[0] > convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0])[0]);
        }
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        assert!(!conversion(&hlg, &output).src_clamp);
        assert!(!conversion(&ImageDescription::HDR_PQ_BT2020, &OutputColorState::SDR).src_clamp);
        assert!(!conversion(&ImageDescription::SDR_SRGB, &OutputColorState::SDR).src_clamp);
    }

    #[test]
    fn identity_exactly_when_passthrough() {
        let gamma22 = ImageDescription {
            transfer: TransferFunction::Gamma22,
            ..ImageDescription::SDR_SRGB
        };
        let outputs = [
            OutputColorState::SDR,
            OutputColorState {
                sdr_transfer: SdrTransfer::Srgb,
                ..OutputColorState::SDR
            },
            hdr_output(),
            OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Srgb),
        ];
        let mut bright = gamma22;
        bright.luminance.max = 400.0;
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        let mut ext = ImageDescription::SDR_SRGB;
        ext.transfer = TransferFunction::ExtSrgb;
        let sources = [ImageDescription::SDR_SRGB, gamma22, bright, ImageDescription::HDR_PQ_BT2020, hlg, ext];
        for output in &outputs {
            for source in &sources {
                assert_eq!(
                    conversion(source, output).is_identity(),
                    output.is_passthrough(source),
                    "{source} on {}",
                    output.description
                );
            }
        }
        // gamma22-tagged content on an SDR output decoding SDR with gamma 2.2 is an identity;
        // on an HDR output it is converted.
        assert!(conversion(&gamma22, &OutputColorState::SDR).is_identity());
        assert!(!conversion(&gamma22, &outputs[1]).is_identity());
        let conv = conversion(&gamma22, &hdr_output());
        assert!(!conv.is_identity());
        assert_eq!(conv.src_tf, TfId::Gamma22);
        assert_eq!(conv.dst_tf, TfId::Pq);
    }

    /// The blur's working state (`render::blur::working_state`, extended linear in the output's
    /// primaries, 1.0 = SDR white) undoes exactly: converting a source into it and then it into
    /// the output equals converting the source into the output, for every source the renderer
    /// draws, on SDR and PQ outputs. Two lines make it so: `is_passthrough` is false on an
    /// extended-linear output (an sRGB or gamma-2.2 source is not already "linear"), and its
    /// `dst_scale` is `1 / sdr_white` for every source, not the source's own `sdr_peak`.
    #[test]
    fn working_state_round_trip_equals_the_direct_conversion() {
        use crate::render::blur::working_state;

        let gamma22 = ImageDescription {
            transfer: TransferFunction::Gamma22,
            ..ImageDescription::SDR_SRGB
        };
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        let mut ext = ImageDescription::SDR_SRGB;
        ext.transfer = TransferFunction::ExtSrgb;
        let sources = [
            ImageDescription::SDR_SRGB,
            gamma22,
            ImageDescription::HDR_PQ_BT2020,
            hlg,
            ext,
            ImageDescription::WINDOWS_SCRGB,
        ];
        let outputs = [
            OutputColorState::SDR,
            OutputColorState {
                sdr_transfer: SdrTransfer::Srgb,
                ..OutputColorState::SDR
            },
            hdr_output(),
            OutputColorState::hdr(None, None, None, 300.0, SdrTransfer::Srgb),
            // SDR content is saturated on its way into the working state and not again on the
            // way out, and Windows scRGB keeps its absolute scale through it.
            hdr_output().with_sdr_saturation(1.6),
            OutputColorState::hdr(None, None, None, 120.0, SdrTransfer::Gamma22).with_sdr_saturation(0.3),
        ];
        for output in &outputs {
            let working = working_state(output);
            // Out of the working state nothing of the SDR mapping but the white level is read.
            let plain = OutputColorState { sdr_saturation: 1.0, ..*output };
            assert_eq!(conversion(&working.description, output), conversion(&working_state(&plain).description, &plain));
            for source in &sources {
                // Not an identity, whatever the source: the working state is never a framebuffer.
                let into = conversion(source, &working);
                assert!(!into.is_identity(), "{source} into the working state of {}", output.description);
                assert!(!working.is_passthrough(source));
                assert!(close(into.dst_scale, 1.0 / output.sdr_white, 1e-9), "{source}");
                let out_of = conversion(&working.description, output);
                for rgb in [[0.2, 0.4, 0.6], [0.5, 0.5, 0.5], [0.05, 0.6, 0.3], [0.9, 0.9, 0.9], [0.0, 0.0, 0.0]] {
                    let lin = convert_pixel(&into, [rgb[0], rgb[1], rgb[2], 1.0]);
                    let through = convert_pixel(&out_of, [lin[0], lin[1], lin[2], 1.0]);
                    let direct = convert_pixel(&conversion(source, output), [rgb[0], rgb[1], rgb[2], 1.0]);
                    for k in 0..3 {
                        // The direct conversion clips to the framebuffer; the working state does not.
                        assert!(
                            (through[k].clamp(0.0, 1.0) - direct[k].clamp(0.0, 1.0)).abs() < 1e-4,
                            "{source} on {} (hdr {}): {through:?} vs {direct:?} for {rgb:?}",
                            output.description,
                            output.is_hdr()
                        );
                    }
                }
            }
        }
        // SDR white of an sRGB source is exactly 1.0 in the working state, on either output.
        for output in &outputs {
            let c = conversion(&ImageDescription::SDR_SRGB, &working_state(output));
            let white = convert_pixel(&c, [1.0, 1.0, 1.0, 1.0]);
            assert!(white[..3].iter().all(|v| (v - 1.0).abs() < 1e-4), "{white:?}");
        }
    }

    /// Windows scRGB on the PQ/BT.2020 output at the default SDR white: 1.0 is 80 cd/m², 125.0 is
    /// 10 000 cd/m², chromaticity is kept, and values outside the BT.709 gamut survive the
    /// primaries matrix (the CPU reference of `selftest`'s scRGB checks).
    #[test]
    fn windows_scrgb_on_an_hdr_output_is_absolute() {
        let conv = conversion(&ImageDescription::WINDOWS_SCRGB, &hdr_output());
        assert!(!conv.is_identity());
        assert_eq!((conv.src_tf, conv.dst_tf), (TfId::Linear, TfId::Pq));
        assert!(!conv.src_clamp, "scRGB is extended range");
        let nits = |rgb: [f32; 3]| {
            let out = convert_pixel(&conv, [rgb[0], rgb[1], rgb[2], 1.0]);
            [0, 1, 2].map(|k| eotf(TransferFunction::Pq, out[k]) * PQ_PEAK)
        };
        // White: R=G=B=1.0 is 80 cd/m², 2.5375 is 203 cd/m², 125.0 is 10 000 cd/m², 0 is black.
        for (value, expected) in [(1.0, 80.0), (2.5375, 203.0), (125.0, 10_000.0), (0.0, 0.0)] {
            for n in nits([value; 3]) {
                assert!(close(n, expected, expected * 2e-3 + 1e-3), "scRGB {value} is {n} cd/m², not {expected}");
            }
        }
        // Red: the same chromaticity, so BT.2020 luma of the result is BT.709 luma of 80 cd/m² red.
        let red = nits([1.0, 0.0, 0.0]);
        let luma = |n: [f32; 3]| 0.2627 * n[0] + 0.6780 * n[1] + 0.0593 * n[2];
        assert!(close(luma(red), 0.2126 * 80.0, 0.05), "{red:?}");
        assert!(red[0] > red[1] && red[1] > red[2], "{red:?}");
        // A colour outside BT.709: BT.2020 green-ish, written as a negative red and blue. The
        // matrix runs on the unclamped values (a clamp first would give 73.56 cd/m² of green),
        // and what is negative after it (blue here) is the framebuffer's to clip.
        let out = nits([-0.2, 1.0, -0.1]);
        let m = primaries_matrix(&Primaries::SRGB, &Primaries::BT2020);
        let exact = mul_vec(&m, &[-16.0, 80.0, -8.0]);
        assert!(exact[2] < 0.0 && exact[0] > 0.0 && exact[1] > 0.0, "{exact:?}");
        assert!(close(out[0], exact[0], 0.2) && close(out[1], exact[1], 0.2), "{out:?} vs {exact:?}");
        let clamped = mul_vec(&m, &[0.0, 80.0, 0.0]);
        assert!((out[1] - clamped[1]).abs() > 1.0, "the negatives were clamped before the matrix");
        assert_eq!(out[2], 0.0);
        // Premultiplied alpha is undone and redone around it.
        let half = convert_pixel(&conv, [0.5, 0.5, 0.5, 0.5]);
        let full = convert_pixel(&conv, [1.0, 1.0, 1.0, 1.0]);
        assert!(close(half[0], full[0] * 0.5, 1e-5) && half[3] == 0.5);
    }

    /// Windows scRGB on an SDR output: the protocol's assumed reference white, 2.5375 (203 cd/m²),
    /// lands on white and everything brighter clips; 1.0 (80 cd/m²) is the gamma 2.2 share of it.
    #[test]
    fn windows_scrgb_on_an_sdr_output_puts_the_assumed_reference_white_on_white() {
        for output in [
            OutputColorState::SDR,
            OutputColorState {
                sdr_white: 300.0,
                ..OutputColorState::SDR
            },
        ] {
            let conv = conversion(&ImageDescription::WINDOWS_SCRGB, &output);
            let encoded = |v: f32| convert_pixel(&conv, [v, v, v, 1.0])[0];
            assert!(close(encoded(2.5375), 1.0, 1e-4), "{}", encoded(2.5375));
            assert_eq!(encoded(125.0), 1.0);
            assert_eq!(encoded(-1.0), 0.0);
            assert!(close(encoded(1.0), (80.0f32 / 203.0).powf(1.0 / 2.2), 1e-4));
        }
    }

    #[test]
    fn windows_scrgb_description_is_extended_linear_srgb() {
        let d = ImageDescription::WINDOWS_SCRGB;
        assert_eq!(d.transfer, TransferFunction::ExtLinear);
        assert_eq!(d.primaries, Primaries::SRGB);
        assert_eq!((d.luminance.min, d.luminance.max, d.luminance.reference_white), (0.0, 80.0, 203.0));
        assert!(d.is_hdr());
        assert!(!hdr_output().is_passthrough(&d));
        assert!(!OutputColorState::SDR.is_passthrough(&d));
    }

    #[test]
    fn convert_argb8888_opaque_white_and_passthrough() {
        let white = [255u8, 255, 255, 255];
        let out = convert_argb8888(&white, &hdr_output());
        let expected = (inverse_eotf(TransferFunction::Pq, 203.0 / 10000.0) * 255.0).round() as u8;
        assert_eq!(out, [expected, expected, expected, 255]);
        assert_eq!(expected, 148);
        // Black stays black, transparent stays transparent.
        assert_eq!(convert_argb8888(&[0, 0, 0, 255], &hdr_output()), [0, 0, 0, 255]);
        assert_eq!(convert_argb8888(&[0, 0, 0, 0], &hdr_output()), [0, 0, 0, 0]);
        // Channel order is preserved (B, G, R, A in memory): pure red stays reddish.
        let red = convert_argb8888(&[0, 0, 255, 255], &hdr_output());
        assert!(red[2] > red[1] && red[1] > red[0], "{red:?}");
        // SDR outputs are a bit-exact passthrough, trailing bytes included.
        let pixels = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        assert_eq!(convert_argb8888(&pixels, &OutputColorState::SDR), pixels);
    }

    /// The twelve sources of the D30 snapshot: every curve, a luminance-scaled SDR range,
    /// other primaries, PQ with and without metadata and HLG.
    fn snapshot_sources() -> [ImageDescription; 12] {
        let sdr = ImageDescription::SDR_SRGB;
        let with_tf = |transfer| ImageDescription { transfer, ..sdr };
        let mut bright = with_tf(TransferFunction::Gamma22);
        bright.luminance.max = 400.0;
        let mut p3 = sdr;
        p3.primaries = Primaries::DISPLAY_P3;
        let mut pq_tagged = ImageDescription::HDR_PQ_BT2020;
        pq_tagged.luminance.reference_white = 100.0;
        pq_tagged.max_cll = Some(1000.0);
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        [
            sdr,
            with_tf(TransferFunction::Gamma22),
            with_tf(TransferFunction::Gamma28),
            ImageDescription {
                luminance: Luminance::BT1886,
                ..with_tf(TransferFunction::Bt1886)
            },
            with_tf(TransferFunction::Power(2.4)),
            with_tf(TransferFunction::ExtLinear),
            with_tf(TransferFunction::ExtSrgb),
            bright,
            p3,
            ImageDescription::HDR_PQ_BT2020,
            pq_tagged,
            hlg,
        ]
    }

    /// The three output states of the D30 snapshot.
    fn snapshot_states() -> [OutputColorState; 3] {
        [
            OutputColorState::SDR,
            OutputColorState {
                sdr_transfer: SdrTransfer::Srgb,
                ..OutputColorState::SDR
            },
            hdr_output(),
        ]
    }

    /// One conversion as a snapshot line; `{:?}` prints every `f32` exactly.
    fn snapshot_line(c: &Conversion) -> String {
        format!(
            "{:?} {:?} {:?} {:?} {:?} {:?} {:?} {:?}",
            c.src_tf, c.src_power, c.src_clamp, c.src_scale, c.matrix, c.dst_tf, c.dst_scale, c.identity
        )
    }

    /// The screenshot's tone mapping at its defaults with the user's display peak.
    const ROLLOFF: HdrToSdr = HdrToSdr::Rolloff {
        knee: ROLLOFF_KNEE,
        peak_cap: 1015.0,
    };

    #[test]
    fn clip_conversions_equal_the_d30_snapshot() {
        // Taken before the roll-off existed: the clip (portal contract D30) must not move.
        let expected: Vec<&str> = include_str!("testdata/d30-conversions.txt").lines().collect();
        let mut actual = Vec::new();
        for state in snapshot_states() {
            assert_eq!(state.hdr_to_sdr, HdrToSdr::Clip);
            for source in snapshot_sources() {
                let conv = conversion(&source, &state);
                assert_eq!(conv.tone, None, "{source} on {}", state.description);
                actual.push(snapshot_line(&conv));
            }
        }
        assert_eq!(actual.len(), 36);
        for (i, (a, e)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, e, "snapshot line {}", i + 1);
        }
        assert_eq!(actual.len(), expected.len());
    }

    /// Every SDR mapping a display in HDR mode can have: white levels, both curves, saturations.
    fn sdr_mappings() -> Vec<OutputColorState> {
        let mut states = Vec::new();
        for sdr_white in [80.0, 203.0, 300.0, 480.0] {
            for sdr_transfer in [SdrTransfer::Gamma22, SdrTransfer::Srgb] {
                for saturation in [0.0, 0.5, 1.0, 1.4, 2.0] {
                    states.push(
                        OutputColorState::hdr(None, None, None, sdr_white, sdr_transfer).with_sdr_saturation(saturation),
                    );
                }
            }
        }
        states
    }

    /// The whole of the guarantee: on a display in HDR mode, real HDR content is converted
    /// from its own description and from nothing of the SDR mapping. Whatever `sdr_white`,
    /// `sdr_transfer` and `sdr_saturation` are, the conversion of a PQ, an HLG or a Windows
    /// scRGB source is bit for bit the one of the defaults, directly and into the blur's
    /// working state (where only the unit, SDR white, differs: the same cd/m² come out).
    #[test]
    fn no_sdr_setting_reaches_real_hdr_content() {
        use crate::render::blur::working_state;

        let pq = ImageDescription::HDR_PQ_BT2020;
        let mut pq_p3 = pq;
        pq_p3.primaries = Primaries::DISPLAY_P3;
        let mut pq_tagged = pq;
        pq_tagged.luminance.reference_white = 100.0;
        pq_tagged.max_cll = Some(1000.0);
        pq_tagged.mastering = Some(MasteringDisplay {
            primaries: Primaries::DISPLAY_P3,
            min_luminance: 0.005,
            max_luminance: 4000.0,
        });
        let mut hlg = pq;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        let mut hlg_bright = hlg;
        hlg_bright.luminance.max = 2000.0;
        let mut scrgb_like = ImageDescription::WINDOWS_SCRGB;
        scrgb_like.primaries = Primaries::BT2020;
        scrgb_like.luminance.max = 100.0;
        let sources = [pq, pq_p3, pq_tagged, hlg, hlg_bright, ImageDescription::WINDOWS_SCRGB, scrgb_like];
        let reference = hdr_output();
        let pixels = [[0.0, 0.0, 0.0, 1.0], [0.25, 0.5, 0.75, 1.0], [0.9, 0.1, 0.4, 1.0], [0.3, 0.2, 0.1, 0.5], [1.0, 1.0, 1.0, 1.0]];

        for source in &sources {
            assert!(source.is_hdr(), "{source}");
            let expected = conversion(source, &reference);
            for state in sdr_mappings() {
                let name = format!("{source} with sdr_white {} {:?} saturation {}", state.sdr_white, state.sdr_transfer, state.sdr_saturation);
                // Directly: the very same conversion, every bit of it.
                let direct = conversion(source, &state);
                assert_eq!(snapshot_line(&direct), snapshot_line(&expected), "{name}");
                assert_eq!(direct.tone, None);
                for px in pixels {
                    let (a, b) = (convert_pixel(&direct, px), convert_pixel(&expected, px));
                    assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "{name}: {px:?}");
                }
                // Into the working state: the same decode, the same cd/m² and the same matrix as
                // with the defaults; only the unit they are written in is that state's SDR white.
                let into = conversion(source, &working_state(&state));
                let into_reference = conversion(source, &working_state(&reference));
                assert_eq!(into.dst_scale, 1.0 / state.sdr_white, "{name}");
                assert_eq!(
                    snapshot_line(&Conversion { dst_scale: into_reference.dst_scale, ..into }),
                    snapshot_line(&into_reference),
                    "{name}"
                );
            }
        }
        // PQ in the framebuffer's own primaries is not even converted: the identity, whatever
        // the mapping, which is also what keeps it on a plane.
        for state in sdr_mappings() {
            assert!(conversion(&pq, &state).is_identity());
            assert!(conversion(&pq_tagged, &state).is_identity());
            assert!(state.is_passthrough(&pq));
        }
    }

    /// Windows scRGB on a display in HDR mode is absolute at every SDR white level: 1.0 is 80
    /// cd/m² and 125.0 is 10 000, as the protocol defines it. (It used to follow `sdr_white`,
    /// an SDR setting brightening an HDR game.) On an SDR display nothing changed.
    #[test]
    fn windows_scrgb_is_absolute_at_every_sdr_white() {
        for sdr_white in [80.0, 203.0, 300.0, 480.0] {
            let state = OutputColorState::hdr(None, None, None, sdr_white, SdrTransfer::Gamma22);
            let conv = conversion(&ImageDescription::WINDOWS_SCRGB, &state);
            assert_eq!((conv.src_tf, conv.src_scale, conv.dst_tf), (TfId::Linear, 80.0, TfId::Pq));
            for (value, expected) in [(1.0, 80.0), (2.5375, 203.0), (12.5, 1000.0), (125.0, 10_000.0)] {
                let out = convert_pixel(&conv, [value, value, value, 1.0]);
                let nits = eotf(TransferFunction::Pq, out[0]) * PQ_PEAK;
                assert!(close(nits, expected, expected * 2e-3), "{value} at sdr_white {sdr_white}: {nits} cd/m²");
            }
        }
        assert!(ImageDescription::WINDOWS_SCRGB.is_absolute_linear());
        // Extended linear light whose 1.0 is its reference white has no scale but SDR white.
        let relative = ImageDescription {
            transfer: TransferFunction::ExtLinear,
            ..ImageDescription::SDR_SRGB
        };
        assert!(!relative.is_absolute_linear());
        let bright = OutputColorState::hdr(None, None, None, 300.0, SdrTransfer::Gamma22);
        assert_eq!(conversion(&relative, &bright).src_scale, 300.0);
        // The working description itself (1.0 = SDR white) is not absolute either.
        assert!(!crate::render::blur::working_state(&bright).description.is_absolute_linear());
        // Nor is PQ or sRGB "absolute linear": only extended linear light.
        assert!(!ImageDescription::HDR_PQ_BT2020.is_absolute_linear());
        assert!(!ImageDescription::SDR_SRGB.is_absolute_linear());
        // An SDR display: its reference white on white, as before, whatever `sdr_white`.
        for sdr_white in [203.0, 300.0] {
            let sdr = OutputColorState { sdr_white, ..OutputColorState::SDR };
            let conv = conversion(&ImageDescription::WINDOWS_SCRGB, &sdr);
            assert!(close(conv.src_scale * conv.dst_scale, 80.0 / 203.0, 1e-6));
        }
    }

    /// `sdr_saturation` changes the matrix of an SDR source on a display in HDR mode and
    /// nothing else anywhere: not an HDR-capable source, not an SDR display (whatever the
    /// state carries), and 1.0 is no change at all.
    #[test]
    fn saturation_touches_only_sdr_sources_on_a_display_in_hdr_mode() {
        use crate::render::blur::working_state;

        let mut sources = snapshot_sources().to_vec();
        sources.push(ImageDescription::WINDOWS_SCRGB);
        let mut states = snapshot_states().to_vec();
        states.push(OutputColorState::hdr(None, None, None, 300.0, SdrTransfer::Srgb));
        let working: Vec<OutputColorState> = states.iter().map(working_state).collect();
        states.extend(working);
        let mut touched = 0;
        for state in &states {
            assert_eq!(state.sdr_saturation, 1.0);
            for source in &sources {
                let exact = conversion(source, state);
                for saturation in [0.0, 0.5, 1.0, 1.3, 2.0, f32::NAN, f32::INFINITY, -1.0] {
                    let conv = conversion(source, &state.with_sdr_saturation(saturation));
                    let name = format!("{source} on {} (hdr display {}), saturation {saturation}", state.description, state.hdr_display);
                    // A nonsensical value is 1.0, a negative one 0.0.
                    let effective = if saturation.is_finite() { saturation.clamp(0.0, 2.0) } else { 1.0 };
                    if !state.hdr_display || source.is_hdr() || effective == 1.0 {
                        assert_eq!(snapshot_line(&conv), snapshot_line(&exact), "{name}");
                        assert_eq!(conv.tone, exact.tone);
                    } else {
                        assert_ne!(conv.matrix, exact.matrix, "{name}");
                        assert_eq!(Conversion { matrix: exact.matrix, ..conv }, exact, "{name}");
                        touched += 1;
                    }
                }
            }
        }
        // Six of the thirteen sources are SDR (the five bounded curves and Display P3), on two
        // HDR displays and their two working states, at five settings that are not 1.0.
        assert_eq!(sources.iter().filter(|s| !s.is_hdr()).count(), 6);
        assert_eq!(touched, 6 * 4 * 5);
        // An SDR display that carries the setting (it is kept with the SDR mapping) ignores it.
        let carrying = OutputColorState::SDR.with_sdr_saturation(1.8);
        assert_eq!(conversion(&sources[1], &carrying), conversion(&sources[1], &OutputColorState::SDR));
        assert!(carrying.is_passthrough(&ImageDescription::SDR_SRGB));
    }

    /// What the saturation is: the colour's distance from the grey of its own luminance, times
    /// the setting, in linear light. White, black and every grey stay put, the luminance of
    /// every colour is kept, 0.0 is the grey picture, and hue is kept (the three differences
    /// scale together).
    #[test]
    fn saturation_scales_chroma_around_the_luminance_and_keeps_greys() {
        // The matrix: every row sums to 1, and 1.0 (or nonsense) is no matrix at all.
        for primaries in [Primaries::SRGB, Primaries::DISPLAY_P3, Primaries::BT2020, Primaries::ADOBE_RGB] {
            assert_eq!(saturation_matrix(&primaries, 1.0), None);
            assert_eq!(saturation_matrix(&primaries, f32::NAN), None);
            for saturation in [0.0, 0.5, 1.5, 2.0] {
                let m = saturation_matrix(&primaries, saturation).unwrap();
                for row in m.chunks(3) {
                    assert!(close(row.iter().sum::<f32>(), 1.0, 1e-6), "{row:?}");
                }
                // More than the most is the most.
                assert_eq!(saturation_matrix(&primaries, 9.0), saturation_matrix(&primaries, 2.0));
            }
        }
        let m = saturation_matrix(&Primaries::SRGB, 0.0).unwrap();
        for (weight, expected) in m[..3].iter().zip([0.2126, 0.7152, 0.0722]) {
            assert!(close(*weight, expected, 2e-4), "{m:?}");
        }
        // Degenerate primaries: BT.709's weights rather than a division by nothing.
        let broken = Primaries { white: Chromaticity::new(0.3, 0.0), ..Primaries::SRGB };
        let m = saturation_matrix(&broken, 0.0).unwrap();
        assert!(m.iter().all(|v| v.is_finite()) && close(m[0] + m[1] + m[2], 1.0, 1e-6));

        // Through the whole conversion, sRGB on the PQ display, in cd/m² of BT.2020.
        let nits = |saturation: f32, rgb: [f32; 3]| {
            let conv = conversion(&ImageDescription::SDR_SRGB, &hdr_output().with_sdr_saturation(saturation));
            let out = convert_pixel(&conv, [rgb[0], rgb[1], rgb[2], 1.0]);
            [0, 1, 2].map(|k| eotf(TransferFunction::Pq, out[k]) * PQ_PEAK)
        };
        let luma = |n: [f32; 3]| 0.2627 * n[0] + 0.6780 * n[1] + 0.0593 * n[2];
        for saturation in [0.0, 0.4, 1.0, 1.5, 2.0] {
            // Greys: the same code as at 1.0, to the last 10-bit step and far beyond.
            for grey in [0.0, 0.1, 0.5, 0.75, 1.0] {
                let exact = conversion(&ImageDescription::SDR_SRGB, &hdr_output());
                let conv = conversion(&ImageDescription::SDR_SRGB, &hdr_output().with_sdr_saturation(saturation));
                let (a, b) = (convert_pixel(&conv, [grey; 4]), convert_pixel(&exact, [grey; 4]));
                for k in 0..3 {
                    assert!((a[k] - b[k]).abs() < 2e-6, "grey {grey} at {saturation}: {a:?} vs {b:?}");
                }
            }
            // Colours that stay inside BT.2020 at every setting: the luminance is the content's,
            // and the distance from grey is the setting's multiple, channel by channel.
            for rgb in [[0.6, 0.5, 0.45], [0.4, 0.5, 0.55], [0.55, 0.6, 0.5]] {
                let (exact, now) = (nits(1.0, rgb), nits(saturation, rgb));
                let y = luma(exact);
                assert!(close(luma(now), y, y * 2e-3 + 0.02), "{rgb:?} at {saturation}: {} vs {y}", luma(now));
                for k in 0..3 {
                    let expected = y + saturation * (exact[k] - y);
                    assert!(expected > 0.0, "{rgb:?} leaves the gamut at {saturation}");
                    assert!(close(now[k], expected, expected * 4e-3 + 0.05), "{rgb:?} at {saturation}: {now:?} vs {expected}");
                }
                if saturation == 0.0 {
                    assert!(close(now[0], now[1], 0.05) && close(now[1], now[2], 0.05), "{now:?}");
                }
            }
        }
        // A stronger colour at 1.5 is outside sRGB (its blue would be negative there) and inside
        // BT.2020, where it is exact: this is the room an HDR display has that SDR mode has not.
        let (exact, vivid) = (nits(1.0, [0.8, 0.4, 0.3]), nits(1.5, [0.8, 0.4, 0.3]));
        let y = luma(exact);
        for k in 0..3 {
            let expected = y + 1.5 * (exact[k] - y);
            assert!(expected > 0.0 && close(vivid[k], expected, expected * 4e-3 + 0.05), "{vivid:?} vs {expected}");
        }
        assert!(close(luma(vivid), y, y * 2e-3));
        // Pushed past BT.2020 the encode clips what is negative and no more: pure red at 2.0.
        let red = nits(2.0, [1.0, 0.0, 0.0]);
        assert!(red[0] > nits(1.0, [1.0, 0.0, 0.0])[0] && red[1] == 0.0 && red[2] == 0.0, "{red:?}");
        // The cursor image takes the same road (it is converted on the CPU for its plane).
        let cursor = |saturation: f32| convert_argb8888(&[40, 80, 200, 255], &hdr_output().with_sdr_saturation(saturation));
        assert_ne!(cursor(1.5), cursor(1.0));
        assert_eq!(cursor(0.0)[0], cursor(0.0)[2]);
    }

    #[test]
    fn rolloff_touches_only_hdr_sources_on_sdr_targets() {
        let sources = snapshot_sources();
        for clip in snapshot_states() {
            let tone_mapped = OutputColorState {
                hdr_to_sdr: ROLLOFF,
                ..clip
            };
            for source in &sources {
                let plain = conversion(source, &clip);
                let conv = conversion(source, &tone_mapped);
                let name = format!("{source} on {}", clip.description);
                if clip.is_hdr() || !source.is_hdr() {
                    // HDR targets and every SDR source: exactly the clip's conversion.
                    assert_eq!(conv, plain, "{name}");
                } else {
                    // Everything but `tone` is the clip's.
                    assert_eq!(Conversion { tone: None, ..conv }, plain, "{name}");
                }
            }
            // White stays white: SDR sources convert identically, pixel for pixel.
            for source in sources.iter().filter(|s| !s.is_hdr()) {
                let plain = conversion(source, &clip);
                let conv = conversion(source, &tone_mapped);
                for i in 0..=64 {
                    let v = i as f32 / 64.0;
                    for px in [[v, v, v, 1.0], [v, 0.3, 1.0 - v, 1.0], [v * 0.5, v * 0.25, 0.0, 0.5]] {
                        let (a, b) = (convert_pixel(&plain, px), convert_pixel(&conv, px));
                        assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits), "{source}: {px:?}");
                    }
                }
            }
        }
        // Which sources get the roll-off on the SDR target: the ones whose peak exceeds
        // reference white. Extended linear with a plain range peaks at white: plain clip.
        let sdr = OutputColorState {
            hdr_to_sdr: ROLLOFF,
            ..OutputColorState::SDR
        };
        let toned: Vec<bool> = sources.iter().map(|s| conversion(s, &sdr).tone.is_some()).collect();
        let expected = [
            false, false, false, false, false, false, false, true, false, true, true, true,
        ];
        assert_eq!(toned, expected);
        // PQ with max_cll 1000 against its reference white of 100: w = 10, S = 91.
        let tone = conversion(&sources[10], &sdr).tone.unwrap();
        assert_eq!(tone.lref, 100.0);
        assert_eq!(tone.knee, ROLLOFF_KNEE);
        assert!(close(tone.s_peak, 91.0, 1e-3), "{tone:?}");
        // Untagged PQ peaks at 10000, capped at the display's 1015: w = 5, S = 41.
        let tone = conversion(&ImageDescription::HDR_PQ_BT2020, &sdr).tone.unwrap();
        assert!(close(tone.s_peak, 41.0, 1e-3), "{tone:?}");
        // A cap at or below reference white leaves the clip.
        let low_cap = OutputColorState {
            hdr_to_sdr: HdrToSdr::Rolloff {
                knee: ROLLOFF_KNEE,
                peak_cap: 203.0,
            },
            ..OutputColorState::SDR
        };
        assert_eq!(conversion(&ImageDescription::HDR_PQ_BT2020, &low_cap).tone, None);
    }

    #[test]
    fn rolloff_is_the_identity_up_to_the_knee() {
        for peak in [400.0, 1015.0, 4000.0, 10000.0] {
            let r = Rolloff::new(203.0, peak, ROLLOFF_KNEE).unwrap();
            for i in 0..=1000 {
                let nits = 0.9 * 203.0 * i as f32 / 1000.0;
                assert_eq!(r.map(nits).to_bits(), nits.to_bits(), "{nits} at peak {peak}");
                let rgb = [nits, nits * 0.5, 0.0];
                assert_eq!(r.map_rgb(rgb), rgb);
            }
        }
        // And so is a conversion's CPU path: a PQ pixel below the knee converts as with the clip.
        let plain = conversion(&ImageDescription::HDR_PQ_BT2020, &OutputColorState::SDR);
        let sdr = OutputColorState {
            hdr_to_sdr: ROLLOFF,
            ..OutputColorState::SDR
        };
        let toned = conversion(&ImageDescription::HDR_PQ_BT2020, &sdr);
        for nits in [0.0, 1.0, 50.0, 100.0, 180.0] {
            let v = inverse_eotf(TransferFunction::Pq, nits / PQ_PEAK);
            let px = [v, v * 0.9, v * 0.3, 1.0];
            assert_eq!(convert_pixel(&plain, px), convert_pixel(&toned, px), "{nits}");
        }
    }

    #[test]
    fn rolloff_brings_the_peak_to_reference_white() {
        for peak in [210.0, 300.0, 400.0, 1015.0, 4000.0, 10000.0] {
            let r = Rolloff::new(203.0, peak, ROLLOFF_KNEE).unwrap();
            assert!(close(r.map(peak) / 203.0, 1.0, 1e-4), "{peak}: {}", r.map(peak));
            // Anything brighter than the stated peak clips at reference white.
            for above in [peak * 1.001, peak * 2.0, 1e6] {
                assert!(
                    close(r.map(above), 203.0, 1e-4 * 203.0),
                    "{above} at {peak}: {}",
                    r.map(above)
                );
            }
        }
        // The same through the CPU conversion: PQ at the display's peak is white, twice that too.
        let sdr = OutputColorState {
            hdr_to_sdr: ROLLOFF,
            ..OutputColorState::SDR
        };
        let conv = conversion(&ImageDescription::HDR_PQ_BT2020, &sdr);
        for nits in [1015.0, 2030.0] {
            let v = inverse_eotf(TransferFunction::Pq, nits / PQ_PEAK);
            let out = convert_pixel(&conv, [v, v, v, 1.0]);
            for c in &out[..3] {
                assert!(close(*c, 1.0, 1e-3), "{nits}: {out:?}");
            }
        }
    }

    #[test]
    fn rolloff_increases_strictly_from_the_knee_to_the_peak() {
        for peak in [210.0, 400.0, 1015.0] {
            let r = Rolloff::new(203.0, peak, ROLLOFF_KNEE).unwrap();
            let start = 0.9 * 203.0;
            let mut last = r.map(start);
            for i in 1..=10_000 {
                let nits = start + (peak - start) * i as f32 / 10_000.0;
                let y = r.map(nits);
                assert!(y > last, "{nits} at peak {peak}: {y} after {last}");
                last = y;
            }
        }
        // At 10000 cd/m² the curve is flatter near the peak than f32 can resolve in 10000
        // steps: it may only wobble by the rounding of its last bit (15 µcd/m² at 203).
        let r = Rolloff::new(203.0, 10000.0, ROLLOFF_KNEE).unwrap();
        let start = 0.9 * 203.0;
        let mut last = r.map(start);
        for i in 1..=10_000 {
            let nits = start + (10000.0 - start) * i as f32 / 10_000.0;
            let y = r.map(nits);
            assert!(y >= last - 3e-5, "{nits}: {y} after {last}");
            last = last.max(y);
        }
    }

    #[test]
    fn rolloff_value_and_slope_are_continuous_at_the_knee() {
        // Knees up to 0.95: above that the curve bends so fast that differences f32 can
        // resolve no longer see the slope at the knee itself.
        for knee in [0.5, 0.8, 0.9, 0.95] {
            for peak in [2.0, 5.0, 49.26] {
                // Reference white 1.0 keeps the arithmetic in x units.
                let r = Rolloff::new(1.0, peak, knee).unwrap();
                assert_eq!(r.map(knee), knee);
                // The slope just above the knee (Richardson extrapolation of two one-sided
                // differences cancels the curvature term) is the identity's 1.
                let slope = |h: f32| (r.map(knee + h) - r.map(knee)) / h;
                let right = 2.0 * slope(5e-4) - slope(1e-3);
                assert!(close(right, 1.0, 1e-3), "knee {knee}, peak {peak}: slope {right}");
                assert!(close(r.map(knee + 1e-4), knee + 1e-4, 1e-3), "knee {knee}, peak {peak}");
            }
        }
    }

    #[test]
    fn rolloff_keeps_paper_white_at_0_95() {
        for peak in [400.0, 1015.0, 4000.0, 10000.0] {
            let r = Rolloff::new(203.0, peak, ROLLOFF_KNEE).unwrap();
            let paper = r.map(203.0) / 203.0;
            assert!(close(paper, 0.950, 1e-3), "{peak}: {paper}");
        }
        // The closed form (1 + k) / 2 + (1 - k) / (2 S²) for every peak from 210 to 10000.
        let k = ROLLOFF_KNEE;
        for peak in (210..=10_000).step_by(7).map(|p| p as f32) {
            let r = Rolloff::new(203.0, peak, k).unwrap();
            let s = (peak / 203.0 - k) / (1.0 - k);
            let closed = (1.0 + k) / 2.0 + (1.0 - k) / (2.0 * s * s);
            let paper = r.map(203.0) / 203.0;
            assert!(close(paper, closed, 1e-5), "{peak}: {paper} vs {closed}");
        }
        let r = Rolloff::new(203.0, 300.0, k).unwrap();
        assert!(close(r.map(203.0) / 203.0, 0.9515, 1e-4), "{}", r.map(203.0) / 203.0);
    }

    #[test]
    fn rolloff_keeps_channel_ratios() {
        let r = Rolloff::new(203.0, 1015.0, ROLLOFF_KNEE).unwrap();
        for rgb in [
            [800.0, 400.0, 100.0],
            [203.0, 20.0, 190.0],
            [5.0, 3000.0, 1.0],
            [250.0, 250.0, 0.0],
        ] {
            let out = r.map_rgb(rgb);
            let m = rgb[0].max(rgb[1]).max(rgb[2]);
            // The brightest channel follows `map`.
            assert!(
                close(out[0].max(out[1]).max(out[2]), r.map(m), 1e-3),
                "{rgb:?}: {out:?}"
            );
            for c in 0..3 {
                let ratio = out[c] / out[0].max(out[1]).max(out[2]);
                assert!(close(ratio, rgb[c] / m, 1e-5), "{rgb:?}: {out:?}");
            }
        }
    }

    #[test]
    fn rolloff_new_refuses_what_needs_no_roll_off() {
        assert!(Rolloff::new(203.0, 203.0, 0.9).is_none());
        assert!(Rolloff::new(203.0, 203.0 * 1.01, 0.9).is_none());
        assert!(Rolloff::new(203.0, 203.0 * 1.02, 0.9).is_some());
        assert!(Rolloff::new(203.0, 100.0, 0.9).is_none());
        for bad in [f32::NAN, 0.0, -1.0, f32::INFINITY] {
            assert!(Rolloff::new(bad, 1000.0, 0.9).is_none(), "lref {bad}");
            assert!(Rolloff::new(203.0, bad, 0.9).is_none(), "peak {bad}");
        }
        for knee in [0.0, 1.0, -0.5, 1.5, f32::NAN] {
            assert!(Rolloff::new(203.0, 1000.0, knee).is_none(), "knee {knee}");
        }
        let r = Rolloff::new(203.0, 1015.0, 0.9).unwrap();
        assert_eq!(r.lref, 203.0);
        assert_eq!(r.knee, 0.9);
        assert!(close(r.s_peak, 41.0, 1e-3), "{r:?}");
    }

    #[test]
    fn rolloff_matches_the_design_tables() {
        // 03 §6.5 (reference white 203 cd/m², knee 0.90): SDR linear per input cd/m².
        let inputs = [100.0, 180.0, 203.0, 250.0, 300.0, 400.0, 600.0, 1000.0];
        let rows: [(f32, [f32; 8]); 3] = [
            (1015.0, [0.493, 0.887, 0.950, 0.977, 0.986, 0.992, 0.997, 1.000]),
            (400.0, [0.493, 0.887, 0.950, 0.979, 0.990, 1.0, 1.0, 1.0]),
            (10000.0, [0.493, 0.887, 0.950, 0.977, 0.985, 0.992, 0.995, 0.998]),
        ];
        for (peak, expected) in rows {
            let r = Rolloff::new(203.0, peak, ROLLOFF_KNEE).unwrap();
            for (nits, want) in inputs.iter().zip(expected) {
                let got = r.map(*nits) / 203.0;
                assert!(close(got, want, 1e-3), "peak {peak}, {nits} cd/m²: {got}, table {want}");
            }
            assert!(close(r.map(peak) / 203.0, 1.0, 1e-3));
        }
        // The knee table (peak 1015): paper white and twice paper white.
        for (knee, paper, double) in [
            (0.80, 0.900, 0.974),
            (0.85, 0.925, 0.984),
            (0.90, 0.950, 0.992),
            (0.95, 0.975, 0.998),
        ] {
            let r = Rolloff::new(203.0, 1015.0, knee).unwrap();
            assert!(close(r.map(203.0) / 203.0, paper, 1e-3), "knee {knee}");
            assert!(close(r.map(406.0) / 203.0, double, 1e-3), "knee {knee}");
        }
    }

    #[test]
    fn source_peak_follows_the_metadata() {
        let pq = ImageDescription::HDR_PQ_BT2020;
        assert_eq!(source_peak(&pq, 203.0), 10000.0);
        let mastering = MasteringDisplay {
            primaries: Primaries::BT2020,
            min_luminance: 0.005,
            max_luminance: 4000.0,
        };
        let mastered = ImageDescription {
            mastering: Some(mastering),
            ..pq
        };
        assert_eq!(source_peak(&mastered, 203.0), 4000.0);
        let with_cll = ImageDescription {
            max_cll: Some(1000.0),
            ..mastered
        };
        assert_eq!(source_peak(&with_cll, 203.0), 1000.0);
        // Invalid metadata is skipped, in order.
        let bad_cll = ImageDescription {
            max_cll: Some(f32::NAN),
            ..mastered
        };
        assert_eq!(source_peak(&bad_cll, 203.0), 4000.0);
        let bad_both = ImageDescription {
            max_cll: Some(0.0),
            mastering: Some(MasteringDisplay {
                max_luminance: -1.0,
                ..mastering
            }),
            ..pq
        };
        assert_eq!(source_peak(&bad_both, 203.0), 10000.0);
        // HLG: its description's peak (the protocol's 1000 by default, sane when nonsense).
        let mut hlg = pq;
        hlg.transfer = TransferFunction::Hlg;
        hlg.luminance = Luminance::HLG;
        assert_eq!(source_peak(&hlg, 203.0), 1000.0);
        hlg.luminance.max = 4000.0;
        assert_eq!(source_peak(&hlg, 203.0), 4000.0);
        hlg.luminance.max = f32::NAN;
        assert_eq!(source_peak(&hlg, 203.0), 1000.0);
        // SDR-relative curves: SDR white times the range above reference white.
        let mut ext = ImageDescription::SDR_SRGB;
        ext.transfer = TransferFunction::ExtSrgb;
        assert_eq!(source_peak(&ext, 203.0), 203.0);
        ext.luminance.max = 400.0;
        assert!(close(source_peak(&ext, 203.0), 1015.0, 1e-3));
        assert!(close(source_peak(&ext, 250.0), 1250.0, 1e-3));
        // A nonsensical SDR white falls back to the default.
        assert!(close(source_peak(&ext, f32::NAN), 1015.0, 1e-3));
        ext.luminance.reference_white = 0.0;
        assert_eq!(source_peak(&ext, 203.0), 203.0);
    }
}
