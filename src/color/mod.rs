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

pub mod icc;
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
    /// Protocol defaults for BT.1886 content (Rec. ITU-R BT.2035): 0.01 / 100 / 100.
    pub const BT1886: Luminance = Luminance {
        min: 0.01,
        max: 100.0,
        reference_white: 100.0,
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

    /// Windows scRGB (`wp_color_manager_v1.create_windows_scrgb`): extended linear light in sRGB
    /// primaries, nominal 1.0 = 80 cd/m² (`luminance.max`; 125.0 is 10 000 cd/m²), negative and
    /// greater-than-1.0 values meaningful.
    ///
    /// The protocol leaves the reference white unknown and says to assume R=G=B=2.5375, which is
    /// 203 cd/m² of ITU-R BT.2408, when the compositor has to: that is `reference_white`. The
    /// ordinary conversion then puts it on the output's SDR white ([`math::sdr_range_scale`] is
    /// 80 / 203), which is exactly the absolute 80 cd/m² per unit at the default `sdr_white` of
    /// 203, and on an SDR output white lands on 2.5375.
    pub const WINDOWS_SCRGB: ImageDescription = ImageDescription {
        transfer: TransferFunction::ExtLinear,
        primaries: Primaries::SRGB,
        luminance: Luminance {
            min: 0.0,
            max: 80.0,
            reference_white: 203.0,
        },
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

    /// Whether this description's encoded range tops out at its reference white, i.e. the
    /// content is plain SDR (`luminance.max == reference_white`, which is what every SDR
    /// default yields). Descriptions with a wider range are scaled by
    /// [`math::conversion`] so that reference white still lands on SDR white.
    pub fn is_sdr_range(&self) -> bool {
        math::sdr_range_scale(&self.luminance) == 1.0
    }

    /// Whether this is extended linear light with an absolute scale of its own: its nominal 1.0
    /// is `luminance.max` cd/m² and is *not* its reference white. That is Windows scRGB (1.0 is
    /// 80 cd/m², the reference white assumed at 203) and every parametric description like it.
    ///
    /// Such content is real HDR that says what every value is in cd/m², as PQ and HLG do, so a
    /// display in HDR mode shows it at those luminances whatever the SDR white level is
    /// ([`math::conversion`]). Extended linear light whose 1.0 *is* its reference white has no
    /// scale but SDR white and keeps following it.
    pub fn is_absolute_linear(&self) -> bool {
        self.transfer == TransferFunction::ExtLinear && !self.is_sdr_range()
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SdrTransfer {
    #[default]
    Gamma22,
    Srgb,
}

/// How HDR content is brought into an SDR target (`docs/HDR.md`, "HDR content on SDR
/// targets").
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum HdrToSdr {
    /// Reference white to 1.0, everything brighter clipped (portal contract D30): the display
    /// and every capture but the native screenshot's stills.
    #[default]
    Clip,
    /// [`math::Rolloff`]: HDR-tagged sources ([`ImageDescription::is_hdr`]) keep everything up
    /// to `knee` times reference white and roll off above it, their peak (at most `peak_cap`
    /// cd/m²) landing on reference white. SDR sources convert exactly as with `Clip`, so they
    /// stay bit-exact ("white stays white").
    Rolloff {
        /// Where the roll-off starts, relative to reference white.
        knee: f32,
        /// The most the source's peak is taken to be, cd/m² (the display's peak).
        peak_cap: f32,
    },
}

/// How an output's framebuffer is encoded and how SDR content is mapped into it.
///
/// The three `sdr_*` values are the *SDR mapping*: they say how SDR content is shown while the
/// display is in HDR mode, and they are all that may change a pixel there. Real HDR content
/// (PQ, HLG, Windows scRGB) is converted from what its own description says and from nothing
/// here: [`math::conversion`] is the same for it whatever these three hold (tested).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputColorState {
    /// Encoding of the framebuffer (`SDR_SRGB` or `HDR_PQ_BT2020`).
    pub description: ImageDescription,
    /// Luminance at which SDR reference white is shown in HDR mode, cd/m².
    pub sdr_white: f32,
    /// Curve used to decode SDR content in HDR mode.
    pub sdr_transfer: SdrTransfer,
    /// Saturation of SDR content in HDR mode (`sdr_saturation`): 1.0 is exact, 0.0 is grey,
    /// more is more vivid ([`math::saturation_matrix`]). Only read for a display in HDR mode
    /// ([`OutputColorState::hdr_display`]) and only for SDR sources (not
    /// [`ImageDescription::is_hdr`]).
    pub sdr_saturation: f32,
    /// Whether the display is in HDR mode: true for its PQ framebuffer and for the blur's
    /// working state of one (`render::blur::working_state`), which is extended linear and so
    /// cannot say it itself. It is what the SDR mapping and the absolute scale of Windows
    /// scRGB ([`ImageDescription::is_absolute_linear`]) go by.
    pub hdr_display: bool,
    /// How HDR sources are brought into the SDR range. Only read when the target is SDR
    /// (description not PQ or HLG); [`OutputColorState::is_passthrough`] ignores it, so it
    /// never changes which sources pass through. `Clip` everywhere but the native
    /// screenshot's stills.
    pub hdr_to_sdr: HdrToSdr,
}

impl OutputColorState {
    /// Default SDR white level for HDR mode (ITU-R BT.2408).
    pub const DEFAULT_SDR_WHITE: f32 = 203.0;

    /// The SDR state: sRGB passthrough.
    pub const SDR: OutputColorState = OutputColorState {
        description: ImageDescription::SDR_SRGB,
        sdr_white: Self::DEFAULT_SDR_WHITE,
        sdr_transfer: SdrTransfer::Gamma22,
        sdr_saturation: 1.0,
        hdr_display: false,
        hdr_to_sdr: HdrToSdr::Clip,
    };

    /// The most `sdr_saturation` may be: twice the content's own.
    pub const MAX_SDR_SATURATION: f32 = 2.0;

    /// An HDR (PQ / BT.2020) state with the given mastering metadata and SDR mapping.
    ///
    /// The description keeps the PQ luminance range (`Luminance::PQ`: the 10000 cd/m² swing
    /// of the ST 2084 EOTF, which is what clients see through `get_information`); the
    /// display's actual range lives only in `mastering`, and `reference_white` is the SDR
    /// white level.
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
        description.luminance.reference_white = sdr_white;
        OutputColorState {
            description,
            sdr_white,
            sdr_transfer,
            sdr_saturation: 1.0,
            hdr_display: true,
            hdr_to_sdr: HdrToSdr::Clip,
        }
    }

    /// This state with SDR content at `saturation` (see [`OutputColorState::sdr_saturation`]).
    pub fn with_sdr_saturation(mut self, saturation: f32) -> Self {
        self.sdr_saturation = saturation;
        self
    }

    /// Whether the framebuffer is PQ encoded.
    pub fn is_hdr(&self) -> bool {
        self.description.transfer == TransferFunction::Pq
    }

    /// Whether pixels encoded as `source` can be shown on this output without any conversion.
    ///
    /// This is the single predicate behind both the renderer's identity conversion
    /// ([`math::conversion`] returns [`math::Conversion::IDENTITY`] exactly when this is true)
    /// and the backend's direct-scanout eligibility, so the two can never disagree:
    ///
    /// * on an HDR output: same curve and same primaries as the framebuffer (PQ/BT.2020);
    ///   luminance metadata does not change absolute PQ pixel values;
    /// * on an SDR output: same primaries, a plain SDR range (`luminance.max ==
    ///   reference_white`, see [`ImageDescription::is_sdr_range`]) and a curve the display
    ///   applies itself: sRGB (the framebuffer's own encoding), or the very curve the output
    ///   uses to decode SDR content (`gamma22` by default), since decoding and re-encoding
    ///   with the same curve is the identity. Sources tagged with a wider luminance range
    ///   have to be scaled and go through the shader;
    /// * on an extended-linear output (the blur's working state, never a display): nothing, every
    ///   source is decoded into linear light, sRGB and gamma-2.2 ones included.
    pub fn is_passthrough(&self, source: &ImageDescription) -> bool {
        if source.primaries != self.description.primaries || self.description.transfer == TransferFunction::ExtLinear {
            return false;
        }
        if self.is_hdr() {
            return source.transfer == self.description.transfer;
        }
        if !source.is_sdr_range() {
            return false;
        }
        // A display that says what its own curve is (an ICC profile's, not sRGB's): only what
        // is encoded with that very curve is shown as it is.
        if !matches!(self.description.transfer, TransferFunction::Srgb | TransferFunction::ExtSrgb) {
            return source.transfer == self.description.transfer;
        }
        matches!(
            (source.transfer, self.sdr_transfer),
            (TransferFunction::Srgb, _) | (TransferFunction::Gamma22, SdrTransfer::Gamma22)
        )
    }
}

/// Requested HDR behaviour of an output (config `hdr = "off" | "on" | "auto"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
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

#[cfg(test)]
mod tests {
    use super::*;

    fn hdr_output() -> OutputColorState {
        OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22)
    }

    #[test]
    fn hdr_state_keeps_the_pq_range_and_puts_the_display_range_in_mastering() {
        let mastering = MasteringDisplay {
            primaries: Primaries::BT2020,
            min_luminance: 0.0001,
            max_luminance: 1015.0,
        };
        let state = OutputColorState::hdr(Some(mastering), Some(1015.0), Some(265.0), 250.0, SdrTransfer::Srgb);
        assert_eq!(state.description.luminance.min, Luminance::PQ.min);
        assert_eq!(state.description.luminance.max, Luminance::PQ.max);
        assert_eq!(state.description.luminance.reference_white, 250.0);
        assert_eq!(state.description.mastering, Some(mastering));
        assert_eq!(state.description.max_cll, Some(1015.0));
        assert_eq!(state.description.max_fall, Some(265.0));
        assert_eq!(state.sdr_white, 250.0);
        assert!(state.is_hdr());
        // Without mastering metadata the description is the plain HDR default.
        let mut plain = ImageDescription::HDR_PQ_BT2020;
        plain.luminance.reference_white = 203.0;
        assert_eq!(hdr_output().description, plain);
    }

    #[test]
    fn bt1886_luminance_defaults_follow_the_protocol() {
        assert_eq!(Luminance::BT1886.min, 0.01);
        assert_eq!(Luminance::BT1886.max, 100.0);
        assert_eq!(Luminance::BT1886.reference_white, 100.0);
        let bt1886 = ImageDescription {
            transfer: TransferFunction::Bt1886,
            luminance: Luminance::BT1886,
            ..ImageDescription::SDR_SRGB
        };
        assert!(bt1886.is_sdr_range());
        assert!(!bt1886.is_hdr());
    }

    #[test]
    fn passthrough_on_sdr_outputs() {
        let sdr = OutputColorState::SDR;
        assert!(sdr.is_passthrough(&ImageDescription::SDR_SRGB));
        // gamma22-tagged content on an output decoding SDR with gamma 2.2: identity.
        let gamma22 = ImageDescription {
            transfer: TransferFunction::Gamma22,
            ..ImageDescription::SDR_SRGB
        };
        assert!(sdr.is_passthrough(&gamma22));
        // ... but not when the output decodes SDR with the piecewise sRGB curve.
        let sdr_srgb_decode = OutputColorState {
            sdr_transfer: SdrTransfer::Srgb,
            ..OutputColorState::SDR
        };
        assert!(!sdr_srgb_decode.is_passthrough(&gamma22));
        assert!(sdr_srgb_decode.is_passthrough(&ImageDescription::SDR_SRGB));
        // Other curves, other primaries and HDR content need the shader.
        for transfer in [
            TransferFunction::Gamma28,
            TransferFunction::Bt1886,
            TransferFunction::ExtSrgb,
            TransferFunction::ExtLinear,
            TransferFunction::Pq,
            TransferFunction::Hlg,
            TransferFunction::Power(2.2),
        ] {
            let source = ImageDescription {
                transfer,
                ..ImageDescription::SDR_SRGB
            };
            assert!(!sdr.is_passthrough(&source), "{transfer:?}");
        }
        let p3 = ImageDescription {
            primaries: Primaries::DISPLAY_P3,
            ..ImageDescription::SDR_SRGB
        };
        assert!(!sdr.is_passthrough(&p3));
        // A wider luminance range than reference white must be scaled: not a passthrough.
        let bright = ImageDescription {
            transfer: TransferFunction::Gamma22,
            luminance: Luminance {
                min: 0.2,
                max: 400.0,
                reference_white: 80.0,
            },
            ..ImageDescription::SDR_SRGB
        };
        assert!(!bright.is_sdr_range());
        assert!(!sdr.is_passthrough(&bright));
        let bright_srgb = ImageDescription {
            transfer: TransferFunction::Srgb,
            ..bright
        };
        assert!(!sdr.is_passthrough(&bright_srgb));
    }

    #[test]
    fn passthrough_on_hdr_outputs() {
        let hdr = hdr_output();
        assert!(hdr.is_passthrough(&ImageDescription::HDR_PQ_BT2020));
        // Luminance metadata does not change PQ pixel values.
        let mut tagged = ImageDescription::HDR_PQ_BT2020;
        tagged.luminance.reference_white = 100.0;
        tagged.max_cll = Some(4000.0);
        assert!(hdr.is_passthrough(&tagged));
        // Nothing SDR is a passthrough in HDR mode, gamma 2.2 included.
        assert!(!hdr.is_passthrough(&ImageDescription::SDR_SRGB));
        let gamma22 = ImageDescription {
            transfer: TransferFunction::Gamma22,
            ..ImageDescription::SDR_SRGB
        };
        assert!(!hdr.is_passthrough(&gamma22));
        let hlg = ImageDescription {
            transfer: TransferFunction::Hlg,
            ..ImageDescription::HDR_PQ_BT2020
        };
        assert!(!hdr.is_passthrough(&hlg));
        let p3 = ImageDescription {
            primaries: Primaries::DISPLAY_P3,
            ..ImageDescription::HDR_PQ_BT2020
        };
        assert!(!hdr.is_passthrough(&p3));
    }

    #[test]
    fn existing_states_clip_and_passthrough_ignores_the_tone_mapping() {
        assert_eq!(OutputColorState::SDR.hdr_to_sdr, HdrToSdr::Clip);
        assert_eq!(hdr_output().hdr_to_sdr, HdrToSdr::Clip);
        assert_eq!(HdrToSdr::default(), HdrToSdr::Clip);
        let rolloff = HdrToSdr::Rolloff {
            knee: 0.9,
            peak_cap: 1015.0,
        };
        let mut hlg = ImageDescription::HDR_PQ_BT2020;
        hlg.transfer = TransferFunction::Hlg;
        let mut bright = ImageDescription::SDR_SRGB;
        bright.luminance.max = 400.0;
        let gamma22 = ImageDescription {
            transfer: TransferFunction::Gamma22,
            ..ImageDescription::SDR_SRGB
        };
        let sources = [
            ImageDescription::SDR_SRGB,
            gamma22,
            bright,
            ImageDescription::HDR_PQ_BT2020,
            hlg,
        ];
        for clip in [OutputColorState::SDR, hdr_output()] {
            let tone_mapped = OutputColorState {
                hdr_to_sdr: rolloff,
                ..clip
            };
            for source in &sources {
                assert_eq!(
                    clip.is_passthrough(source),
                    tone_mapped.is_passthrough(source),
                    "{source}"
                );
            }
        }
    }
}
