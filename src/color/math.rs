//! Exact colour maths: transfer functions, chromaticity matrices and per-draw conversions.
//!
//! The CPU implementation here is the reference for the GLSL in `shaders/color.glsl`; unit
//! tests pin the constants. Everything is `f32` because that is what the shaders use.
//!
//! NOTE: stub; the real implementation replaces every `todo!()`.

#![allow(unused_variables)]

use super::{ImageDescription, OutputColorState, Primaries, TransferFunction};

/// Transfer function identifiers shared with the shaders (`shaders/color.glsl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TfId {
    /// No curve (values already in the target encoding).
    Identity = 0,
    Srgb = 1,
    Gamma22 = 2,
    Gamma28 = 3,
    Bt1886 = 4,
    Linear = 5,
    Pq = 6,
    Hlg = 7,
    Power = 8,
}

/// Everything a draw needs to convert a source encoding into the output encoding.
///
/// Pipeline (all in the fragment shader): `decode(src_tf, v) * src_scale` gives linear light
/// in cd/m²; `matrix * rgb` converts primaries; `encode(dst_tf, rgb * dst_scale)` produces the
/// framebuffer value. For a passthrough conversion `is_identity()` is true and the shader does
/// no arithmetic at all.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Conversion {
    pub src_tf: TfId,
    /// Exponent for `TfId::Power` sources (unused otherwise).
    pub src_power: f32,
    /// cd/m² per decoded unit of the source.
    pub src_scale: f32,
    /// Row-major 3x3 RGB-to-RGB matrix (source primaries to output primaries).
    pub matrix: [f32; 9],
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
        matrix: [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0],
        dst_tf: TfId::Identity,
        dst_scale: 1.0,
        identity: true,
    };

    pub fn is_identity(&self) -> bool {
        self.identity
    }
}

/// Computes the conversion from `source` pixels to `output`'s framebuffer encoding.
pub fn conversion(source: &ImageDescription, output: &OutputColorState) -> Conversion {
    todo!("colour conversion")
}

/// Applies `conversion` to one linear-premultiplied RGBA pixel on the CPU (reference path).
///
/// `rgba` is in the source encoding with premultiplied alpha; the result is in the output
/// encoding with premultiplied alpha, unclamped.
pub fn convert_pixel(conversion: &Conversion, rgba: [f32; 4]) -> [f32; 4] {
    todo!("cpu conversion")
}

/// Converts an 8-bit premultiplied `ARGB8888` (BGRA in memory) sRGB image to `output`'s
/// encoding, quantised back to 8 bits. Used for the hardware cursor image on HDR outputs.
pub fn convert_argb8888(pixels: &[u8], output: &OutputColorState) -> Vec<u8> {
    todo!("cursor image conversion")
}

/// Electro-optical transfer: encoded value to linear (relative to the curve's own white).
pub fn eotf(tf: TransferFunction, v: f32) -> f32 {
    todo!()
}

/// Inverse EOTF: linear (relative) to encoded value.
pub fn inverse_eotf(tf: TransferFunction, v: f32) -> f32 {
    todo!()
}

/// RGB-to-XYZ matrix (row-major) for `primaries`, normalised so that RGB (1,1,1) maps to the
/// white point with Y = 1.
pub fn rgb_to_xyz(primaries: &Primaries) -> [f32; 9] {
    todo!()
}

/// Source-primaries to destination-primaries matrix (row-major), with a Bradford chromatic
/// adaptation when the white points differ.
pub fn primaries_matrix(src: &Primaries, dst: &Primaries) -> [f32; 9] {
    todo!()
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

/// Inverts a row-major 3x3 matrix (`None` if singular).
pub fn inverse3(m: &[f32; 9]) -> Option<[f32; 9]> {
    todo!()
}
