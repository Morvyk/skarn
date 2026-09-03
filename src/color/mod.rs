//! Colour management: image descriptions, output colour states and the maths between them.
//!
//! * [`ImageDescription`] says how a buffer's pixels are encoded (transfer function, primaries,
//!   luminance, optional HDR metadata). Client surfaces get one through
//!   `wp_color_management_v1` ([`protocol`]); everything else is sRGB SDR.
//! * [`OutputColorState`] says how an output's framebuffer is encoded and how SDR content is
//!   mapped into it when the output is in HDR mode.
//! * [`math`] holds the exact transfer functions, chromaticity matrices and the per-draw
//!   [`math::Conversion`] the renderer applies (identity when source and output agree).
//!
//! See `docs/HDR.md` for the design.

pub mod math;
pub mod protocol;

use std::fmt;

/// A transfer function (opto-electronic encoding of pixel values).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TransferFunction {
    /// IEC 61966-2-1 sRGB piecewise curve.
    Srgb,
    /// sRGB curve extended to values outside `[0, 1]` (scRGB-style, still sRGB primaries).
    ExtSrgb,
    /// Pure power curve with exponent 2.2.
    Gamma22,
    /// Pure power curve with exponent 2.8.
    Gamma28,
    /// ITU-R BT.1886 (treated as a pure 2.4 power curve with zero black lift).
    Bt1886,
    /// Linear light, values may exceed 1.0 (extended range).
    ExtLinear,
    /// SMPTE ST 2084 perceptual quantizer; 1.0 encodes 10000 cd/m².
    Pq,
    /// ITU-R BT.2100 hybrid log-gamma.
    Hlg,
    /// Pure power curve with a custom exponent (`wp_image_description_creator_params_v1.set_tf_power`).
    Power(f32),
}

impl TransferFunction {
    /// Whether values encoded with this curve can describe more than SDR reference white.
    pub fn is_hdr(self) -> bool {
        matches!(self, TransferFunction::Pq | TransferFunction::Hlg | TransferFunction::ExtLinear | TransferFunction::ExtSrgb)
    }
}

/// CIE 1931 xy chromaticity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Chromaticity {
    pub x: f32,
    pub y: f32,
}

impl Chromaticity {
    pub const fn new(x: f32, y: f32) -> Self {
        Chromaticity { x, y }
    }
}

/// RGB primaries plus white point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Primaries {
    pub red: Chromaticity,
    pub green: Chromaticity,
    pub blue: Chromaticity,
    pub white: Chromaticity,
}

impl Primaries {
    /// sRGB / ITU-R BT.709, D65.
    pub const SRGB: Primaries = Primaries {
        red: Chromaticity::new(0.640, 0.330),
        green: Chromaticity::new(0.300, 0.600),
        blue: Chromaticity::new(0.150, 0.060),
        white: Chromaticity::new(0.3127, 0.3290),
    };
    /// ITU-R BT.2020 / BT.2100, D65.
    pub const BT2020: Primaries = Primaries {
        red: Chromaticity::new(0.708, 0.292),
        green: Chromaticity::new(0.170, 0.797),
        blue: Chromaticity::new(0.131, 0.046),
        white: Chromaticity::new(0.3127, 0.3290),
    };
    /// DCI-P3 (theatre white).
    pub const DCI_P3: Primaries = Primaries {
        red: Chromaticity::new(0.680, 0.320),
        green: Chromaticity::new(0.265, 0.690),
        blue: Chromaticity::new(0.150, 0.060),
        white: Chromaticity::new(0.314, 0.351),
    };
    /// Display P3 (P3 primaries, D65).
    pub const DISPLAY_P3: Primaries = Primaries {
        red: Chromaticity::new(0.680, 0.320),
        green: Chromaticity::new(0.265, 0.690),
        blue: Chromaticity::new(0.150, 0.060),
        white: Chromaticity::new(0.3127, 0.3290),
    };
    /// Adobe RGB (1998).
    pub const ADOBE_RGB: Primaries = Primaries {
        red: Chromaticity::new(0.640, 0.330),
        green: Chromaticity::new(0.210, 0.710),
        blue: Chromaticity::new(0.150, 0.060),
        white: Chromaticity::new(0.3127, 0.3290),
    };
    /// CIE 1931 XYZ (identity primaries, E white).
    pub const CIE_XYZ: Primaries = Primaries {
        red: Chromaticity::new(1.0, 0.0),
        green: Chromaticity::new(0.0, 1.0),
        blue: Chromaticity::new(0.0, 0.0),
        white: Chromaticity::new(1.0 / 3.0, 1.0 / 3.0),
    };
}

/// Luminance parameters of an image description, in cd/m².
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Luminance {
    /// Minimum (black) luminance.
    pub min: f32,
    /// Maximum (peak white) luminance.
    pub max: f32,
    /// Reference (diffuse / SDR) white luminance.
    pub reference_white: f32,
}

impl Luminance {
    /// Protocol defaults for sRGB-like content (`wp_color_management_v1`): 0.2 / 80 / 80.
    pub const SDR: Luminance = Luminance {
        min: 0.2,
        max: 80.0,
        reference_white: 80.0,
    };
    /// Protocol defaults for PQ content: 0.005 / 10000 / 203.
    pub const PQ: Luminance = Luminance {
        min: 0.005,
        max: 10000.0,
        reference_white: 203.0,
    };
    /// Protocol defaults for HLG content: 0.005 / 1000 / 203.
    pub const HLG: Luminance = Luminance {
        min: 0.005,
        max: 1000.0,
        reference_white: 203.0,
    };
}

/// Mastering display information (HDR static metadata).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MasteringDisplay {
    pub primaries: Primaries,
    /// Minimum luminance of the mastering display, cd/m².
    pub min_luminance: f32,
    /// Maximum luminance of the mastering display, cd/m².
    pub max_luminance: f32,
}

/// How the pixels of a buffer (or framebuffer) are encoded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImageDescription {
    pub transfer: TransferFunction,
    pub primaries: Primaries,
    pub luminance: Luminance,
    pub mastering: Option<MasteringDisplay>,
    /// Maximum content light level, cd/m².
    pub max_cll: Option<f32>,
    /// Maximum frame-average light level, cd/m².
    pub max_fall: Option<f32>,
}

impl ImageDescription {
    /// Plain sRGB SDR: what every buffer without an explicit description is assumed to be.
    pub const SDR_SRGB: ImageDescription = ImageDescription {
        transfer: TransferFunction::Srgb,
        primaries: Primaries::SRGB,
        luminance: Luminance::SDR,
        mastering: None,
        max_cll: None,
        max_fall: None,
    };

    /// PQ with BT.2020 primaries: the encoding of an HDR output's framebuffer.
    pub const HDR_PQ_BT2020: ImageDescription = ImageDescription {
        transfer: TransferFunction::Pq,
        primaries: Primaries::BT2020,
        luminance: Luminance::PQ,
        mastering: None,
        max_cll: None,
        max_fall: None,
    };

    /// Whether this description can carry more than SDR reference white.
    pub fn is_hdr(&self) -> bool {
        self.transfer.is_hdr() || self.luminance.max > self.luminance.reference_white * 1.01
    }

    /// Whether pixels encoded with `self` can be shown as-is on a framebuffer encoded with
    /// `other` (same curve and primaries; luminance metadata does not change pixel values).
    pub fn is_passthrough_for(&self, other: &ImageDescription) -> bool {
        self.transfer == other.transfer && self.primaries == other.primaries
    }
}

impl fmt::Display for ImageDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let primaries = if self.primaries == Primaries::SRGB {
            "sRGB"
        } else if self.primaries == Primaries::BT2020 {
            "BT.2020"
        } else if self.primaries == Primaries::DISPLAY_P3 {
            "Display P3"
        } else {
            "custom"
        };
        write!(
            f,
            "{:?}/{} (min {} max {} ref {} cd/m²)",
            self.transfer, primaries, self.luminance.min, self.luminance.max, self.luminance.reference_white
        )
    }
}

/// The curve used to decode sRGB-tagged SDR content when it is shown in HDR mode.
///
/// Displays in SDR mode apply roughly a 2.2 power curve, so decoding with the same curve
/// reproduces what the user sees in SDR mode; the piecewise sRGB curve is available for
/// those who prefer it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SdrTransfer {
    #[default]
    Gamma22,
    Srgb,
}

/// How an output's framebuffer is encoded and how SDR content is mapped into it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputColorState {
    /// Encoding of the framebuffer (`SDR_SRGB` or `HDR_PQ_BT2020`).
    pub description: ImageDescription,
    /// Luminance at which SDR reference white is shown in HDR mode, cd/m².
    pub sdr_white: f32,
    /// Curve used to decode SDR content in HDR mode.
    pub sdr_transfer: SdrTransfer,
}

impl OutputColorState {
    /// Default SDR white level for HDR mode (ITU-R BT.2408).
    pub const DEFAULT_SDR_WHITE: f32 = 203.0;

    /// The SDR state: sRGB passthrough.
    pub const SDR: OutputColorState = OutputColorState {
        description: ImageDescription::SDR_SRGB,
        sdr_white: Self::DEFAULT_SDR_WHITE,
        sdr_transfer: SdrTransfer::Gamma22,
    };

    /// An HDR (PQ / BT.2020) state with the given mastering metadata and SDR mapping.
    pub fn hdr(
        mastering: Option<MasteringDisplay>,
        max_cll: Option<f32>,
        max_fall: Option<f32>,
        sdr_white: f32,
        sdr_transfer: SdrTransfer,
    ) -> Self {
        let mut description = ImageDescription::HDR_PQ_BT2020;
        description.mastering = mastering;
        description.max_cll = max_cll;
        description.max_fall = max_fall;
        if let Some(mastering) = mastering {
            description.luminance.max = mastering.max_luminance;
            description.luminance.min = mastering.min_luminance;
        }
        description.luminance.reference_white = sdr_white;
        OutputColorState {
            description,
            sdr_white,
            sdr_transfer,
        }
    }

    /// Whether the framebuffer is PQ encoded.
    pub fn is_hdr(&self) -> bool {
        self.description.transfer == TransferFunction::Pq
    }

    /// Whether pixels encoded as `source` can be shown on this output without any conversion.
    ///
    /// This is the single predicate behind both the renderer's identity conversion and the
    /// backend's direct-scanout eligibility, so the two can never disagree:
    ///
    /// * same curve and same primaries as the framebuffer (PQ/BT.2020 on an HDR output, sRGB
    ///   on an SDR output);
    /// * on an SDR output additionally a source tagged with the very curve the output uses to
    ///   decode SDR content (`gamma22` by default), since decoding and re-encoding with the same
    ///   curve is the identity and the display applies that curve itself.
    pub fn is_passthrough(&self, source: &ImageDescription) -> bool {
        if source.is_passthrough_for(&self.description) {
            return true;
        }
        if self.is_hdr() || source.primaries != self.description.primaries {
            return false;
        }
        match (source.transfer, self.sdr_transfer) {
            (TransferFunction::Gamma22, SdrTransfer::Gamma22) => true,
            (TransferFunction::Srgb, _) => true,
            _ => false,
        }
    }
}

/// Requested HDR behaviour of an output (config `hdr = "off" | "on" | "auto"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub enum ColorMode {
    /// Always SDR (`hdr = "off"`).
    #[default]
    #[serde(rename = "off", alias = "sdr", alias = "false")]
    Sdr,
    /// HDR whenever the output supports it (`hdr = "on"`).
    #[serde(rename = "on", alias = "hdr", alias = "true")]
    Hdr,
    /// SDR until HDR content is visible on the output, then HDR (`hdr = "auto"`).
    #[serde(rename = "auto")]
    Auto,
}
