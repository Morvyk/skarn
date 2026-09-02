//! Exact colour maths: transfer functions, chromaticity matrices and per-draw conversions.
//!
//! The CPU implementation here is the reference for the GLSL in `shaders/color.glsl`, which
//! mirrors it function by function; the unit tests pin the constants against published
//! values. Everything is `f32` because that is what the shaders use.
//!
//! Conventions:
//!
//! * [`eotf`] decodes an encoded value to linear light *relative to the curve's own nominal
//!   peak*: 1.0 is 10000 cd/m² for PQ, the description's `luminance.max` for HLG and SDR
//!   reference white for every SDR-relative curve (sRGB, the power curves, extended linear).
//! * [`conversion`] turns those relative values into cd/m² (`src_scale`), converts the
//!   primaries with an exact chromaticity-derived matrix (Bradford-adapted when the white
//!   points differ) and re-encodes for the output (`dst_scale`, `dst_tf`). SDR sources land on
//!   the output's configured SDR white; sRGB-tagged sources are decoded with the output's
//!   `sdr_transfer` (gamma 2.2 by default) so that SDR content looks exactly as it does when
//!   the output is in SDR mode.
//! * A source whose curve and primaries equal the output's is a passthrough: the conversion is
//!   flagged `identity` and neither the CPU nor the GPU path touches the pixel values.
//! * HDR content on an SDR output is scaled so that its SDR reference white lands on the
//!   output's SDR white and then *clipped* to the SDR range: a plain clip, not a tone mapper.
//!   Out-of-gamut colours are clipped per channel the same way.

use super::{Chromaticity, ImageDescription, Luminance, OutputColorState, Primaries, SdrTransfer, TransferFunction};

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
    /// BT.2100 hybrid log-gamma (inverse OETF plus the OOTF with system gamma 1.2).
    Hlg = 7,
    /// Pure power curve with the exponent carried alongside (`Conversion::src_power`).
    Power = 8,
}

impl TfId {
    /// The identifier as the shaders receive it (a float push constant).
    pub fn as_f32(self) -> f32 {
        self as u32 as f32
    }

    /// The shader identifier and the power exponent for a source transfer function decoded
    /// with its own curve.
    pub fn from_transfer(tf: TransferFunction) -> (TfId, f32) {
        match tf {
            TransferFunction::Srgb | TransferFunction::ExtSrgb => (TfId::Srgb, 1.0),
            TransferFunction::Gamma22 => (TfId::Gamma22, 2.2),
            TransferFunction::Gamma28 => (TfId::Gamma28, 2.8),
            TransferFunction::Bt1886 => (TfId::Bt1886, 2.4),
            TransferFunction::ExtLinear => (TfId::Linear, 1.0),
            TransferFunction::Pq => (TfId::Pq, 1.0),
            TransferFunction::Hlg => (TfId::Hlg, 1.0),
            TransferFunction::Power(p) => (TfId::Power, sane_power(p)),
        }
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
/// Pipeline (all in the fragment shader): `decode(src_tf, v) * src_scale` gives linear light
/// in cd/m²; `matrix * rgb` converts primaries; `encode(dst_tf, rgb * dst_scale)` produces the
/// framebuffer value. For a passthrough conversion `is_identity()` is true and the shader does
/// no arithmetic at all.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conversion {
    /// Curve used to decode the source.
    pub src_tf: TfId,
    /// Exponent for `TfId::Power` sources (unused otherwise).
    pub src_power: f32,
    /// cd/m² per decoded unit of the source.
    pub src_scale: f32,
    /// Row-major 3x3 RGB-to-RGB matrix (source primaries to output primaries).
    pub matrix: [f32; 9],
    /// Curve used to encode for the output.
    pub dst_tf: TfId,
    /// Multiplier applied to linear cd/m² before encoding (e.g. `1 / 10000` for PQ).
    pub dst_scale: f32,
    /// Whether the conversion is a bit-exact passthrough.
    pub identity: bool,
}

impl Conversion {
    /// The identity conversion.
    pub const IDENTITY: Conversion = Conversion {
        src_tf: TfId::Identity,
        src_power: 1.0,
        src_scale: 1.0,
        matrix: IDENTITY3,
        dst_tf: TfId::Identity,
        dst_scale: 1.0,
        identity: true,
    };

    /// Whether the conversion is a bit-exact passthrough.
    pub fn is_identity(&self) -> bool {
        self.identity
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

/// The curve, power exponent and scale (cd/m² per unit) a description decodes to.
fn source_curve(source: &ImageDescription, sdr_tf: TfId, sdr_white: f32) -> (TfId, f32, f32) {
    match source.transfer {
        // sRGB-tagged content is decoded the way the display would in SDR mode.
        TransferFunction::Srgb | TransferFunction::ExtSrgb => (sdr_tf, 1.0, sdr_white),
        TransferFunction::Pq => (TfId::Pq, 1.0, PQ_PEAK),
        TransferFunction::Hlg => (TfId::Hlg, 1.0, sane_hlg_peak(source.luminance.max)),
        other => {
            let (tf, power) = TfId::from_transfer(other);
            (tf, power, sdr_white)
        }
    }
}

/// Computes the conversion from `source` pixels to `output`'s framebuffer encoding.
///
/// The result is the identity when `source.is_passthrough_for(&output.description)`;
/// otherwise the source is decoded to cd/m², converted to the output primaries and encoded
/// with the output's curve (PQ, or the SDR curve scaled so that `output.sdr_white` becomes 1.0
/// and everything brighter clips).
pub fn conversion(source: &ImageDescription, output: &OutputColorState) -> Conversion {
    if source.is_passthrough_for(&output.description) {
        return Conversion::IDENTITY;
    }
    let sdr_white = sane_sdr_white(output.sdr_white);
    let sdr_tf = TfId::from_sdr_transfer(output.sdr_transfer);
    let (src_tf, src_power, src_scale) = source_curve(source, sdr_tf, sdr_white);
    let matrix = primaries_matrix(&source.primaries, &output.description.primaries);
    let (dst_tf, dst_scale) = match output.description.transfer {
        TransferFunction::Pq => (TfId::Pq, 1.0 / PQ_PEAK),
        TransferFunction::Hlg => (TfId::Hlg, 1.0 / sane_hlg_peak(output.description.luminance.max)),
        TransferFunction::Srgb | TransferFunction::ExtSrgb => (sdr_tf, 1.0 / sdr_white),
        other => (TfId::from_transfer(other).0, 1.0 / sdr_white),
    };
    Conversion {
        src_tf,
        src_power,
        src_scale,
        matrix,
        dst_tf,
        dst_scale,
        identity: false,
    }
}

/// Applies `conversion` to one premultiplied RGBA pixel on the CPU (reference path).
///
/// `rgba` is in the source encoding with premultiplied alpha; the result is in the output
/// encoding with premultiplied alpha, unclamped. This is exactly what `shaders/color.glsl`
/// computes: unpremultiply (pixels with zero alpha are converted as they are), decode, scale
/// to cd/m², matrix, scale for the output, encode, re-premultiply.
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
    rgb = decode_rgb(conversion.src_tf, conversion.src_power, rgb);
    for v in &mut rgb {
        *v *= conversion.src_scale;
    }
    rgb = mul_vec(&conversion.matrix, &rgb);
    for v in &mut rgb {
        *v *= conversion.dst_scale;
    }
    rgb = encode_rgb(conversion.dst_tf, rgb);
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

/// HLG EOTF for an achromatic value: inverse OETF followed by the OOTF (`Y^1.2`), relative to
/// the nominal peak. Colour pixels use the luminance-based OOTF in [`decode_rgb`].
fn hlg_eotf(v: f32) -> f32 {
    hlg_inverse_oetf(v).powf(HLG_GAMMA)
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
pub fn decode_channel(tf: TfId, power: f32, v: f32) -> f32 {
    match tf {
        TfId::Identity | TfId::Linear => v,
        TfId::Srgb => srgb_eotf_ext(v),
        TfId::Gamma22 => power_eotf_ext(v, 2.2),
        TfId::Gamma28 => power_eotf_ext(v, 2.8),
        TfId::Bt1886 => power_eotf_ext(v, 2.4),
        TfId::Pq => pq_eotf(v),
        TfId::Hlg => hlg_eotf(v),
        TfId::Power => power_eotf_ext(v, power),
    }
}

/// Encodes one channel with a shader curve identifier (`shaders/color.glsl`: `encode1`).
/// Every curve except `Linear` clips to `[0, 1]` first.
pub fn encode_channel(tf: TfId, v: f32) -> f32 {
    match tf {
        TfId::Identity | TfId::Linear => v,
        TfId::Srgb => srgb_inverse_eotf_ext(v.clamp(0.0, 1.0)),
        TfId::Gamma22 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.2),
        TfId::Gamma28 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.8),
        TfId::Bt1886 => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.4),
        TfId::Pq => pq_inverse_eotf(v),
        TfId::Hlg => hlg_inverse_eotf(v),
        // Power curves are never an output encoding; treat them as gamma 2.2.
        TfId::Power => power_inverse_eotf_ext(v.clamp(0.0, 1.0), 2.2),
    }
}

/// Decodes an RGB triple to linear light relative to the curve's peak (`color.glsl`:
/// `decode`). HLG applies the BT.2100 OOTF with the pixel's luminance, `Y_s^0.2 * rgb_s`.
pub fn decode_rgb(tf: TfId, power: f32, rgb: [f32; 3]) -> [f32; 3] {
    if tf == TfId::Hlg {
        let s = [hlg_inverse_oetf(rgb[0]), hlg_inverse_oetf(rgb[1]), hlg_inverse_oetf(rgb[2])];
        let ys = (HLG_LUMA[0] * s[0] + HLG_LUMA[1] * s[1] + HLG_LUMA[2] * s[2]).max(0.0);
        let gain = ys.powf(HLG_GAMMA - 1.0);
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
pub fn encode_rgb(tf: TfId, rgb: [f32; 3]) -> [f32; 3] {
    [encode_channel(tf, rgb[0]), encode_channel(tf, rgb[1]), encode_channel(tf, rgb[2])]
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
        let grey = decode_rgb(TfId::Hlg, 1.0, [0.6, 0.6, 0.6]);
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
        // HLG 75% is 203 cd/m², i.e. PQ 0.5807.
        let out = convert_pixel(&conv, [0.75, 0.75, 0.75, 1.0]);
        assert!(close(out[0], 0.5807, 2e-3), "{out:?}");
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
}
