//! ICC display profiles: what a monitor's own colours are, read from the file a calibration
//! tool or the vendor wrote (`[outputs] icc_profile`).
//!
//! Skarn reads the *matrix/TRC* model of a profile, which every display profile for an RGB
//! monitor carries: the three colorants (`rXYZ`, `gXYZ`, `bXYZ`) and the three tone curves
//! (`rTRC`, `gTRC`, `bTRC`). From them it takes the monitor's primaries and its curve
//! ([`DisplayProfile`]), which become the encoding of the output's SDR framebuffer; the renderer
//! then converts every surface to it as it converts to any other encoding
//! ([`super::math::conversion`]). Lookup tables (`A2B`/`B2A`) and the calibration ramp some
//! tools store beside the profile (`vcgt`) are not read.
//!
//! **White.** A profile's colorants are adapted to the profile connection space's white (D50),
//! and their sum is the monitor's white there. Skarn shows white as the monitor's own white
//! (what ICC calls relative colorimetric, and what every display does without a profile): the
//! colorants are adapted so that their sum is D65, the white every description in Skarn has,
//! and so content white is `(1, 1, 1)` on the monitor.
//!
//! **Curve.** The renderer encodes for a monitor with one of the curves it knows: sRGB's, or a
//! power curve of any exponent. A profile's curve that is one of those is taken as it is; any
//! other (sampled, or parametric with an offset) is replaced by the power curve that fits it
//! best, and [`DisplayProfile::curve_error`] says how far that is from what the profile holds.
//!
//! A profile describes the monitor in SDR mode. In HDR mode the monitor is driven with PQ and
//! BT.2020 as its metadata say, and no profile is applied.

use std::{fmt, path::Path};

use super::{
    math::{self, mul_vec},
    Chromaticity, Primaries, TransferFunction,
};

/// The largest profile file read: display profiles are a few kilobytes, with lookup tables a
/// few megabytes.
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// D65, the white of every description in Skarn.
const D65: Chromaticity = Chromaticity::new(0.3127, 0.3290);

/// How close the primaries a profile yields must be to a standard set, in each chromaticity
/// coordinate, to be taken for exactly that set (a profile's 16.16 fixed point and its
/// adaptation matrix round differently in every tool).
const PRIMARIES_SNAP: f32 = 0.0015;

/// How far a tone curve may be from sRGB's at worst (of a range of 1) to be sRGB's.
const SRGB_CURVE_SNAP: f32 = 0.003;

/// How close a fitted exponent must be to 2.2, 2.4 or 2.8 to be that curve.
const POWER_SNAP: f32 = 0.01;

/// What a display profile says of a monitor, as far as Skarn uses it.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayProfile {
    /// The profile's description, when it has one that reads.
    pub name: Option<String>,
    /// The monitor's primaries, with D65 as white (see the module documentation).
    pub primaries: Primaries,
    /// The monitor's curve: sRGB's or a power curve.
    pub transfer: TransferFunction,
    /// How far `transfer` is from the profile's own curves at worst, of a range of 1: zero or
    /// close to it when the profile holds such a curve, more when one was fitted.
    pub curve_error: f32,
}

/// Why a file is not a profile Skarn can use.
#[derive(Debug)]
pub enum IccError {
    /// The file cannot be read.
    Io(std::io::Error),
    /// The file is larger than any display profile.
    TooLarge(u64),
    /// Not an ICC profile: too short, no `acsp` signature, or a table that points outside it.
    NotAProfile(&'static str),
    /// A profile of something that is no RGB monitor: a printer, a scanner, a CMYK space.
    NotADisplay(String),
    /// A profile without the matrix/TRC model (only lookup tables), or with a broken one.
    NoMatrix(&'static str),
}

impl fmt::Display for IccError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IccError::Io(err) => write!(f, "{err}"),
            IccError::TooLarge(size) => write!(f, "{size} bytes is too large for a display profile"),
            IccError::NotAProfile(why) => write!(f, "not an ICC profile: {why}"),
            IccError::NotADisplay(what) => write!(f, "not the profile of an RGB monitor: {what}"),
            IccError::NoMatrix(why) => write!(f, "no usable matrix/TRC model: {why}"),
        }
    }
}

impl std::error::Error for IccError {}

/// The file an `icc_profile` setting names: as written, with a leading `~/` or `$HOME/` being
/// the home directory. `None` for a path that is neither absolute nor under those: a profile is
/// never looked for relative to wherever Skarn was started.
pub fn path_of(setting: &str) -> Option<std::path::PathBuf> {
    if let Some(rest) = setting.strip_prefix("~/").or_else(|| setting.strip_prefix("$HOME/")) {
        let home = std::env::var_os("HOME").filter(|home| !home.is_empty())?;
        return Some(Path::new(&home).join(rest));
    }
    let path = Path::new(setting);
    path.is_absolute().then(|| path.to_path_buf())
}

/// Reads the display profile in the file `path`.
pub fn load(path: &Path) -> Result<DisplayProfile, IccError> {
    let size = std::fs::metadata(path).map_err(IccError::Io)?.len();
    if size > MAX_FILE {
        return Err(IccError::TooLarge(size));
    }
    parse(&std::fs::read(path).map_err(IccError::Io)?)
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// An `s15Fixed16Number`.
fn fixed_at(bytes: &[u8], at: usize) -> Option<f64> {
    Some(f64::from(i32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) / 65536.0)
}

/// The data of the tag `signature`: its type and what follows the type's eight bytes.
fn tag<'a>(bytes: &'a [u8], signature: &[u8; 4]) -> Option<(&'a [u8], &'a [u8])> {
    let count = u32_at(bytes, 128)? as usize;
    for index in 0..count.min(1024) {
        let entry = 132 + index * 12;
        if bytes.get(entry..entry + 4)? != signature {
            continue;
        }
        let offset = u32_at(bytes, entry + 4)? as usize;
        let size = u32_at(bytes, entry + 8)? as usize;
        let data = bytes.get(offset..offset.checked_add(size)?)?;
        return Some((data.get(..4)?, data.get(8..)?));
    }
    None
}

/// An `XYZType` tag's first value.
fn xyz(bytes: &[u8], signature: &[u8; 4]) -> Option<[f64; 3]> {
    let (kind, data) = tag(bytes, signature)?;
    (kind == b"XYZ ").then_some(())?;
    Some([fixed_at(data, 0)?, fixed_at(data, 4)?, fixed_at(data, 8)?])
}

/// A tone curve of a profile: how an encoded value of a channel becomes light, both 0 ..= 1.
#[derive(Clone, Debug, PartialEq)]
enum Curve {
    /// `curveType` without entries: light is the value.
    Identity,
    /// `curveType` with one entry, or `parametricCurveType` 0: a power curve.
    Power(f64),
    /// `parametricCurveType` 1 to 4, as the seven parameters of type 4: `(a x + b)^g + e` from
    /// `d` on, `c x + f` below.
    Parametric { g: f64, a: f64, b: f64, c: f64, d: f64, e: f64, f: f64 },
    /// `curveType` with more entries: samples from 0 to 1, evenly spaced.
    Sampled(Vec<f64>),
}

impl Curve {
    fn read(bytes: &[u8], signature: &[u8; 4]) -> Option<Curve> {
        let (kind, data) = tag(bytes, signature)?;
        match kind {
            b"curv" => {
                let count = u32_at(data, 0)? as usize;
                match count {
                    0 => Some(Curve::Identity),
                    // A `u8Fixed8Number`.
                    1 => Some(Curve::Power(f64::from(u16_at(data, 4)?) / 256.0)),
                    _ => {
                        let samples = data.get(4..4usize.checked_add(count.checked_mul(2)?)?)?;
                        Some(Curve::Sampled(
                            samples
                                .chunks_exact(2)
                                .map(|pair| f64::from(u16::from_be_bytes([pair[0], pair[1]])) / 65535.0)
                                .collect(),
                        ))
                    }
                }
            }
            b"para" => {
                let p = |index: usize| fixed_at(data, 4 + index * 4);
                let g = p(0)?;
                match u16_at(data, 0)? {
                    0 => Some(Curve::Power(g)),
                    // `(a x + b)^g` from `-b / a` on, 0 below.
                    1 => {
                        let (a, b) = (p(1)?, p(2)?);
                        let d = if a != 0.0 { -b / a } else { 0.0 };
                        Some(Curve::Parametric { g, a, b, c: 0.0, d, e: 0.0, f: 0.0 })
                    }
                    // `(a x + b)^g + c` from `-b / a` on, `c` below.
                    2 => {
                        let (a, b, c) = (p(1)?, p(2)?, p(3)?);
                        let d = if a != 0.0 { -b / a } else { 0.0 };
                        Some(Curve::Parametric { g, a, b, c: 0.0, d, e: c, f: c })
                    }
                    // `(a x + b)^g` from `d` on, `c x` below: sRGB's shape.
                    3 => Some(Curve::Parametric { g, a: p(1)?, b: p(2)?, c: p(3)?, d: p(4)?, e: 0.0, f: 0.0 }),
                    4 => Some(Curve::Parametric { g, a: p(1)?, b: p(2)?, c: p(3)?, d: p(4)?, e: p(5)?, f: p(6)? }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The light of the encoded value `x`, both 0 ..= 1.
    fn at(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        let y = match self {
            Curve::Identity => x,
            Curve::Power(g) => x.powf(*g),
            Curve::Parametric { g, a, b, c, d, e, f } => {
                if x >= *d {
                    (a * x + b).max(0.0).powf(*g) + e
                } else {
                    c * x + f
                }
            }
            Curve::Sampled(samples) => {
                let last = samples.len() - 1;
                let place = x * last as f64;
                let below = (place.floor() as usize).min(last);
                let above = (below + 1).min(last);
                samples[below] + (samples[above] - samples[below]) * (place - below as f64)
            }
        };
        if y.is_finite() {
            y.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// The values a curve is compared at: every 8-bit code.
const STEPS: usize = 256;

/// The curves' mean light at each of [`STEPS`] values.
fn mean_curve(curves: &[Curve; 3]) -> Vec<f64> {
    (0..STEPS)
        .map(|step| {
            let x = step as f64 / (STEPS - 1) as f64;
            curves.iter().map(|curve| curve.at(x)).sum::<f64>() / 3.0
        })
        .collect()
}

/// The furthest `light` is from `curve` at any of the values, of a range of 1.
fn worst(light: &[f64], curve: impl Fn(f64) -> f64) -> f64 {
    light
        .iter()
        .enumerate()
        .map(|(step, y)| (curve(step as f64 / (STEPS - 1) as f64) - y).abs())
        .fold(0.0, f64::max)
}

/// The exponent of the power curve closest to `light` (least squares over the values), by a
/// search of the range display curves lie in.
fn fitted_power(light: &[f64]) -> f64 {
    let error = |g: f64| -> f64 {
        light
            .iter()
            .enumerate()
            .map(|(step, y)| ((step as f64 / (STEPS - 1) as f64).powf(g) - y).powi(2))
            .sum()
    };
    // Golden-section search: the error has one minimum over the exponent.
    let ratio = (5f64.sqrt() - 1.0) / 2.0;
    let (mut low, mut high) = (0.5, 5.0);
    let (mut c, mut d) = (high - ratio * (high - low), low + ratio * (high - low));
    let (mut at_c, mut at_d) = (error(c), error(d));
    for _ in 0..60 {
        if at_c < at_d {
            high = d;
            d = c;
            at_d = at_c;
            c = high - ratio * (high - low);
            at_c = error(c);
        } else {
            low = c;
            c = d;
            at_c = at_d;
            d = low + ratio * (high - low);
            at_d = error(d);
        }
    }
    (low + high) / 2.0
}

fn srgb_eotf(x: f64) -> f64 {
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// The curve Skarn encodes with for a monitor whose profile holds `curves`, and how far it is
/// from them at worst.
fn transfer_of(curves: &[Curve; 3]) -> (TransferFunction, f32) {
    let light = mean_curve(curves);
    let srgb = worst(&light, srgb_eotf);
    if srgb <= f64::from(SRGB_CURVE_SNAP) {
        return (TransferFunction::Srgb, srgb as f32);
    }
    let power = fitted_power(&light) as f32;
    let (transfer, exponent) = if (power - 2.2).abs() <= POWER_SNAP {
        (TransferFunction::Gamma22, 2.2)
    } else if (power - 2.4).abs() <= POWER_SNAP {
        (TransferFunction::Bt1886, 2.4)
    } else if (power - 2.8).abs() <= POWER_SNAP {
        (TransferFunction::Gamma28, 2.8)
    } else {
        (TransferFunction::Power(power), power)
    };
    (transfer, worst(&light, |x| x.powf(f64::from(exponent))) as f32)
}

/// The chromaticity of an XYZ colour; `None` for black.
fn chromaticity(xyz: [f32; 3]) -> Option<Chromaticity> {
    let sum = xyz[0] + xyz[1] + xyz[2];
    (sum.is_finite() && sum > 1e-6).then(|| Chromaticity::new(xyz[0] / sum, xyz[1] / sum))
}

/// `primaries` as the standard set they are within [`PRIMARIES_SNAP`] of, else as they are.
fn snapped(primaries: Primaries) -> Primaries {
    let near = |a: Chromaticity, b: Chromaticity| (a.x - b.x).abs() <= PRIMARIES_SNAP && (a.y - b.y).abs() <= PRIMARIES_SNAP;
    [Primaries::SRGB, Primaries::DISPLAY_P3, Primaries::ADOBE_RGB, Primaries::BT2020]
        .into_iter()
        .find(|standard| {
            near(primaries.red, standard.red) && near(primaries.green, standard.green) && near(primaries.blue, standard.blue)
        })
        .unwrap_or(primaries)
}

/// The profile's description: `multiLocalizedUnicodeType` (version 4) or
/// `textDescriptionType` (version 2).
fn description(bytes: &[u8]) -> Option<String> {
    let (kind, data) = tag(bytes, b"desc")?;
    let text = match kind {
        b"mluc" => {
            // The first record: language, country, length and offset of UTF-16BE text, the
            // offset counted from the tag's start (eight bytes before `data`).
            let (records, size) = (u32_at(data, 0)?, u32_at(data, 4)?);
            (records >= 1 && size >= 12).then_some(())?;
            let length = u32_at(data, 12)? as usize;
            let offset = (u32_at(data, 16)? as usize).checked_sub(8)?;
            let units: Vec<u16> = data
                .get(offset..offset.checked_add(length)?)?
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        b"desc" => {
            let length = u32_at(data, 0)? as usize;
            String::from_utf8_lossy(data.get(4..4usize.checked_add(length)?)?).into_owned()
        }
        _ => return None,
    };
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(120).collect())
}

/// Reads the display profile in `bytes`, the contents of an ICC profile file.
pub fn parse(bytes: &[u8]) -> Result<DisplayProfile, IccError> {
    if bytes.len() < 132 {
        return Err(IccError::NotAProfile("shorter than a profile's header"));
    }
    if &bytes[36..40] != b"acsp" {
        return Err(IccError::NotAProfile("no `acsp` signature"));
    }
    let four = |at: usize| String::from_utf8_lossy(&bytes[at..at + 4]).trim().to_owned();
    // A monitor's profile, or the profile of a colour space (sRGB, Adobe RGB), which describes
    // a monitor that shows exactly that space.
    if !matches!(&bytes[12..16], b"mntr" | b"spac") {
        return Err(IccError::NotADisplay(format!("device class `{}`", four(12))));
    }
    if &bytes[16..20] != b"RGB " {
        return Err(IccError::NotADisplay(format!("colour space `{}`", four(16))));
    }
    if &bytes[20..24] != b"XYZ " {
        return Err(IccError::NoMatrix("its connection space is not XYZ"));
    }
    let colorant = |signature| xyz(bytes, signature).ok_or(IccError::NoMatrix("a colorant (rXYZ, gXYZ, bXYZ) is missing"));
    let colorants = [colorant(b"rXYZ")?, colorant(b"gXYZ")?, colorant(b"bXYZ")?];
    let curve = |signature| Curve::read(bytes, signature).ok_or(IccError::NoMatrix("a tone curve (rTRC, gTRC, bTRC) is missing or unreadable"));
    let curves = [curve(b"rTRC")?, curve(b"gTRC")?, curve(b"bTRC")?];
    if curves.iter().any(|curve| matches!(curve, Curve::Sampled(samples) if samples.len() < 2)) {
        return Err(IccError::NoMatrix("a tone curve has no samples"));
    }

    // The monitor's white where the colorants are: their sum. Adapted to D65, so that white
    // is white (see the module documentation).
    let colorants = colorants.map(|c| [c[0] as f32, c[1] as f32, c[2] as f32]);
    let white: [f32; 3] = std::array::from_fn(|axis| colorants.iter().map(|c| c[axis]).sum());
    let white = chromaticity(white).filter(|_| white[1] > 0.0).ok_or(IccError::NoMatrix("its colorants add up to no white"))?;
    let adapt = math::adaptation(white, D65);
    let adapted = colorants.map(|c| chromaticity(mul_vec(&adapt, &c)));
    let [Some(red), Some(green), Some(blue)] = adapted else {
        return Err(IccError::NoMatrix("a colorant is black"));
    };
    let primaries = Primaries { red, green, blue, white: D65 };
    // Three colours that span no gamut cannot be converted to.
    let area = (green.x - red.x) * (blue.y - red.y) - (blue.x - red.x) * (green.y - red.y);
    if !area.is_finite() || area.abs() < 1e-4 {
        return Err(IccError::NoMatrix("its colorants are no three different colours"));
    }
    let (transfer, curve_error) = transfer_of(&curves);
    Ok(DisplayProfile {
        name: description(bytes),
        primaries: snapped(primaries),
        transfer,
        curve_error,
    })
}

#[cfg(test)]
pub(crate) mod tests;
