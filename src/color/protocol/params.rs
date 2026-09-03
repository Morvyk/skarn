//! Pure logic behind `wp_image_description_creator_params_v1`: parameter accumulation,
//! validation with the protocol's error semantics, unit conversion and the mapping between
//! the protocol's named transfer functions / primaries and [`crate::color`] types.
//!
//! Nothing here touches Wayland objects, so it is unit tested directly. [`information`] is the
//! same in the other direction: the wire values `wp_image_description_info_v1` reports.

use smithay::reexports::wayland_protocols::wp::color_management::v1::server::{
    wp_color_manager_v1::{Primaries as WpPrimaries, TransferFunction as WpTf},
    wp_image_description_creator_params_v1::Error as ParamsError,
};

use crate::color::{Chromaticity, ImageDescription, Luminance, MasteringDisplay, Primaries, TransferFunction};

/// Scale of chromaticity coordinates on the wire (`x * 1_000_000`).
pub const CHROMATICITY_SCALE: f32 = 1_000_000.0;
/// Scale of minimum luminances on the wire (`cd/m² * 10_000`).
pub const MIN_LUMINANCE_SCALE: f32 = 10_000.0;
/// Scale of power-curve exponents on the wire (`exponent * 10_000`).
pub const EXPONENT_SCALE: f32 = 10_000.0;
/// Smallest accepted power-curve exponent on the wire (protocol: at least 1.0).
pub const MIN_EXPONENT: u32 = 10_000;
/// Largest accepted power-curve exponent on the wire (protocol: at most 10.0).
pub const MAX_EXPONENT: u32 = 100_000;

/// Named transfer functions advertised with `supported_tf_named`, in advertisement order.
pub const SUPPORTED_TFS: [WpTf; 8] = [
    WpTf::Srgb,
    WpTf::ExtSrgb,
    WpTf::Gamma22,
    WpTf::Gamma28,
    WpTf::Bt1886,
    WpTf::ExtLinear,
    WpTf::St2084Pq,
    WpTf::Hlg,
];

/// Named primaries advertised with `supported_primaries_named`, in advertisement order.
pub const SUPPORTED_PRIMARIES: [WpPrimaries; 6] = [
    WpPrimaries::Srgb,
    WpPrimaries::Bt2020,
    WpPrimaries::DciP3,
    WpPrimaries::DisplayP3,
    WpPrimaries::AdobeRgb,
    WpPrimaries::Cie1931Xyz,
];

/// Maps a protocol transfer function name to ours (`None` when not supported).
pub fn transfer_from_named(tf: WpTf) -> Option<TransferFunction> {
    Some(match tf {
        WpTf::Srgb => TransferFunction::Srgb,
        WpTf::ExtSrgb => TransferFunction::ExtSrgb,
        WpTf::Gamma22 => TransferFunction::Gamma22,
        WpTf::Gamma28 => TransferFunction::Gamma28,
        WpTf::Bt1886 => TransferFunction::Bt1886,
        WpTf::ExtLinear => TransferFunction::ExtLinear,
        WpTf::St2084Pq => TransferFunction::Pq,
        WpTf::Hlg => TransferFunction::Hlg,
        _ => return None,
    })
}

/// Maps one of our transfer functions to the protocol name (`None` for power curves).
pub fn transfer_to_named(tf: TransferFunction) -> Option<WpTf> {
    Some(match tf {
        TransferFunction::Srgb => WpTf::Srgb,
        TransferFunction::ExtSrgb => WpTf::ExtSrgb,
        TransferFunction::Gamma22 => WpTf::Gamma22,
        TransferFunction::Gamma28 => WpTf::Gamma28,
        TransferFunction::Bt1886 => WpTf::Bt1886,
        TransferFunction::ExtLinear => WpTf::ExtLinear,
        TransferFunction::Pq => WpTf::St2084Pq,
        TransferFunction::Hlg => WpTf::Hlg,
        TransferFunction::Power(_) => return None,
    })
}

/// Maps a protocol primaries name to chromaticities (`None` when not supported).
pub fn primaries_from_named(primaries: WpPrimaries) -> Option<Primaries> {
    Some(match primaries {
        WpPrimaries::Srgb => Primaries::SRGB,
        WpPrimaries::Bt2020 => Primaries::BT2020,
        WpPrimaries::DciP3 => Primaries::DCI_P3,
        WpPrimaries::DisplayP3 => Primaries::DISPLAY_P3,
        WpPrimaries::AdobeRgb => Primaries::ADOBE_RGB,
        WpPrimaries::Cie1931Xyz => Primaries::CIE_XYZ,
        _ => return None,
    })
}

/// Finds the protocol name of a set of chromaticities, if it is one of the supported sets.
pub fn primaries_to_named(primaries: &Primaries) -> Option<WpPrimaries> {
    SUPPORTED_PRIMARIES
        .iter()
        .copied()
        .find(|named| primaries_from_named(*named).as_ref() == Some(primaries))
}

/// Encodes a chromaticity coordinate for the wire.
pub fn encode_coordinate(v: f32) -> i32 {
    (v * CHROMATICITY_SCALE).round() as i32
}

/// Decodes a chromaticity coordinate from the wire.
pub fn decode_coordinate(v: i32) -> f32 {
    v as f32 / CHROMATICITY_SCALE
}

/// Encodes a set of primaries as the eight wire arguments (r, g, b, w; x then y).
pub fn encode_primaries(p: &Primaries) -> [i32; 8] {
    [
        encode_coordinate(p.red.x),
        encode_coordinate(p.red.y),
        encode_coordinate(p.green.x),
        encode_coordinate(p.green.y),
        encode_coordinate(p.blue.x),
        encode_coordinate(p.blue.y),
        encode_coordinate(p.white.x),
        encode_coordinate(p.white.y),
    ]
}

/// Decodes a set of primaries from the eight wire arguments (r, g, b, w; x then y).
pub fn decode_primaries(v: [i32; 8]) -> Primaries {
    Primaries {
        red: Chromaticity::new(decode_coordinate(v[0]), decode_coordinate(v[1])),
        green: Chromaticity::new(decode_coordinate(v[2]), decode_coordinate(v[3])),
        blue: Chromaticity::new(decode_coordinate(v[4]), decode_coordinate(v[5])),
        white: Chromaticity::new(decode_coordinate(v[6]), decode_coordinate(v[7])),
    }
}

/// Encodes a minimum luminance (cd/m²) for the wire (`* 10000`, rounded, saturating).
pub fn encode_min_luminance(v: f32) -> u32 {
    (v * MIN_LUMINANCE_SCALE).round().clamp(0.0, u32::MAX as f32) as u32
}

/// Encodes an unscaled luminance (cd/m²) for the wire (rounded, saturating).
pub fn encode_luminance(v: f32) -> u32 {
    v.round().clamp(0.0, u32::MAX as f32) as u32
}

/// Encodes a power-curve exponent for the wire (`* 10000`, rounded, saturating).
pub fn encode_exponent(v: f32) -> u32 {
    (v * EXPONENT_SCALE).round().clamp(0.0, u32::MAX as f32) as u32
}

/// Whether a set of chromaticities defines a usable colour space: every coordinate is finite,
/// the white point has a positive `y` (its XYZ would be undefined otherwise) and the three
/// primaries are not collinear (otherwise the RGB-to-XYZ matrix is singular and no
/// conversion exists). A primary on the `y = 0` line is fine (CIE XYZ's blue is at 0, 0).
pub fn primaries_are_valid(p: &Primaries) -> bool {
    let finite = [p.red, p.green, p.blue, p.white]
        .iter()
        .all(|c| c.x.is_finite() && c.y.is_finite());
    if !finite || p.white.y <= 0.0 {
        return false;
    }
    // Twice the signed area of the triangle spanned by the primaries.
    let area = (p.green.x - p.red.x) * (p.blue.y - p.red.y) - (p.blue.x - p.red.x) * (p.green.y - p.red.y);
    area.abs() > 1e-6
}

/// The wire values `wp_image_description_info_v1` reports for a description, in event order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Information {
    /// `primaries` (r, g, b, w; x then y, times 1M).
    pub primaries: [i32; 8],
    /// `primaries_named`, when the chromaticities are one of the supported named sets.
    pub primaries_named: Option<WpPrimaries>,
    /// `tf_named` for named curves.
    pub tf_named: Option<WpTf>,
    /// `tf_power` (exponent times 10000) for power curves.
    pub tf_power: Option<u32>,
    /// `luminances`: (min times 10000, max, reference white) in cd/m².
    pub luminances: (u32, u32, u32),
    /// `target_primaries` (the mastering display's, or the primary colour volume's).
    pub target_primaries: [i32; 8],
    /// `target_luminance`: (min times 10000, max) in cd/m².
    pub target_luminance: (u32, u32),
    /// `target_max_cll`, if known.
    pub target_max_cll: Option<u32>,
    /// `target_max_fall`, if known.
    pub target_max_fall: Option<u32>,
}

/// The `wp_image_description_info_v1` values describing `d`.
///
/// The luminances are the description's own (for PQ the 10000 cd/m² swing of the EOTF);
/// the target colour volume is the mastering display when there is one and the primary
/// colour volume otherwise.
pub fn information(d: &ImageDescription) -> Information {
    let (tf_named, tf_power) = match transfer_to_named(d.transfer) {
        Some(named) => (Some(named), None),
        None => match d.transfer {
            TransferFunction::Power(exponent) => (None, Some(encode_exponent(exponent))),
            _ => (None, None),
        },
    };
    let (target_primaries, target_min, target_max) = match &d.mastering {
        Some(m) => (m.primaries, m.min_luminance, m.max_luminance),
        None => (d.primaries, d.luminance.min, d.luminance.max),
    };
    Information {
        primaries: encode_primaries(&d.primaries),
        primaries_named: primaries_to_named(&d.primaries),
        tf_named,
        tf_power,
        luminances: (
            encode_min_luminance(d.luminance.min),
            encode_luminance(d.luminance.max),
            encode_luminance(d.luminance.reference_white),
        ),
        target_primaries: encode_primaries(&target_primaries),
        target_luminance: (encode_min_luminance(target_min), encode_luminance(target_max)),
        target_max_cll: d.max_cll.map(encode_luminance),
        target_max_fall: d.max_fall.map(encode_luminance),
    }
}

/// A protocol error to post on the creator object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatorError {
    /// Protocol error code.
    pub code: ParamsError,
    /// Human-readable message sent with the error.
    pub message: String,
}

impl CreatorError {
    fn new(code: ParamsError, message: impl Into<String>) -> Self {
        CreatorError {
            code,
            message: message.into(),
        }
    }
}

/// Outcome of `create`: the description, or the reason the object must send `failed`.
#[derive(Clone, Debug, PartialEq)]
pub enum Created {
    /// A valid, supported description.
    Ready(ImageDescription),
    /// A valid parameter set the compositor cannot use (`failed(unsupported, msg)`).
    Unsupported(String),
}

/// Accumulates the parameters of a `wp_image_description_creator_params_v1` object.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParamsBuilder {
    transfer: Option<TransferFunction>,
    primaries: Option<Primaries>,
    /// Primary colour volume luminances in cd/m² (`max` is provisional for PQ).
    luminance: Option<Luminance>,
    mastering_primaries: Option<Primaries>,
    /// Mastering luminance range in cd/m² (min, max).
    mastering_luminance: Option<(f32, f32)>,
    max_cll: Option<u32>,
    max_fall: Option<u32>,
}

impl ParamsBuilder {
    /// A builder with nothing set.
    pub fn new() -> Self {
        Self::default()
    }

    /// `set_tf_named` (`None` for an enum value unknown to the bindings).
    pub fn set_tf_named(&mut self, tf: Option<WpTf>) -> Result<(), CreatorError> {
        if self.transfer.is_some() {
            return Err(CreatorError::new(
                ParamsError::AlreadySet,
                "transfer function already set",
            ));
        }
        let transfer = tf
            .and_then(transfer_from_named)
            .ok_or_else(|| CreatorError::new(ParamsError::InvalidTf, "unsupported named transfer function"))?;
        self.transfer = Some(transfer);
        Ok(())
    }

    /// `set_tf_power` (`eexp` is the exponent times 10000).
    pub fn set_tf_power(&mut self, eexp: u32) -> Result<(), CreatorError> {
        if self.transfer.is_some() {
            return Err(CreatorError::new(
                ParamsError::AlreadySet,
                "transfer function already set",
            ));
        }
        if !(MIN_EXPONENT..=MAX_EXPONENT).contains(&eexp) {
            return Err(CreatorError::new(
                ParamsError::InvalidTf,
                format!(
                    "power curve exponent {} out of range [1.0, 10.0]",
                    eexp as f32 / EXPONENT_SCALE
                ),
            ));
        }
        self.transfer = Some(TransferFunction::Power(eexp as f32 / EXPONENT_SCALE));
        Ok(())
    }

    /// `set_primaries_named` (`None` for an enum value unknown to the bindings).
    pub fn set_primaries_named(&mut self, primaries: Option<WpPrimaries>) -> Result<(), CreatorError> {
        if self.primaries.is_some() {
            return Err(CreatorError::new(ParamsError::AlreadySet, "primaries already set"));
        }
        let primaries = primaries
            .and_then(primaries_from_named)
            .ok_or_else(|| CreatorError::new(ParamsError::InvalidPrimariesNamed, "unsupported named primaries"))?;
        self.primaries = Some(primaries);
        Ok(())
    }

    /// `set_primaries` (wire-encoded chromaticities: r, g, b, w; x then y).
    pub fn set_primaries(&mut self, coords: [i32; 8]) -> Result<(), CreatorError> {
        if self.primaries.is_some() {
            return Err(CreatorError::new(ParamsError::AlreadySet, "primaries already set"));
        }
        self.primaries = Some(decode_primaries(coords));
        Ok(())
    }

    /// `set_luminances` (`min_lum` in 1/10000 cd/m², the others in cd/m²).
    pub fn set_luminances(&mut self, min_lum: u32, max_lum: u32, reference_lum: u32) -> Result<(), CreatorError> {
        if self.luminance.is_some() {
            return Err(CreatorError::new(ParamsError::AlreadySet, "luminances already set"));
        }
        let min = min_lum as f32 / MIN_LUMINANCE_SCALE;
        let max = max_lum as f32;
        let reference_white = reference_lum as f32;
        if max <= min || reference_white <= min {
            return Err(CreatorError::new(
                ParamsError::InvalidLuminance,
                format!("max ({max}) and reference ({reference_white}) luminance must exceed min ({min})"),
            ));
        }
        self.luminance = Some(Luminance {
            min,
            max,
            reference_white,
        });
        Ok(())
    }

    /// `set_mastering_display_primaries` (wire-encoded chromaticities).
    pub fn set_mastering_display_primaries(&mut self, coords: [i32; 8]) -> Result<(), CreatorError> {
        if self.mastering_primaries.is_some() {
            return Err(CreatorError::new(
                ParamsError::AlreadySet,
                "mastering display primaries already set",
            ));
        }
        self.mastering_primaries = Some(decode_primaries(coords));
        Ok(())
    }

    /// `set_mastering_luminance` (`min_lum` in 1/10000 cd/m², `max_lum` in cd/m²).
    pub fn set_mastering_luminance(&mut self, min_lum: u32, max_lum: u32) -> Result<(), CreatorError> {
        if self.mastering_luminance.is_some() {
            return Err(CreatorError::new(
                ParamsError::AlreadySet,
                "mastering luminance already set",
            ));
        }
        let min = min_lum as f32 / MIN_LUMINANCE_SCALE;
        let max = max_lum as f32;
        if max <= min {
            return Err(CreatorError::new(
                ParamsError::InvalidLuminance,
                format!("mastering max luminance ({max}) must exceed min ({min})"),
            ));
        }
        self.mastering_luminance = Some((min, max));
        Ok(())
    }

    /// `set_max_cll` (cd/m²).
    pub fn set_max_cll(&mut self, max_cll: u32) -> Result<(), CreatorError> {
        if self.max_cll.is_some() {
            return Err(CreatorError::new(ParamsError::AlreadySet, "max_cll already set"));
        }
        self.max_cll = Some(max_cll);
        Ok(())
    }

    /// `set_max_fall` (cd/m²).
    pub fn set_max_fall(&mut self, max_fall: u32) -> Result<(), CreatorError> {
        if self.max_fall.is_some() {
            return Err(CreatorError::new(ParamsError::AlreadySet, "max_fall already set"));
        }
        self.max_fall = Some(max_fall);
        Ok(())
    }

    /// `create`: validates completeness and consistency (version 1 rules) and builds the
    /// description.
    pub fn create(self) -> Result<Created, CreatorError> {
        let transfer = self
            .transfer
            .ok_or_else(|| CreatorError::new(ParamsError::IncompleteSet, "transfer function not set"))?;
        let primaries = self
            .primaries
            .ok_or_else(|| CreatorError::new(ParamsError::IncompleteSet, "primaries not set"))?;

        let luminance = match self.luminance {
            // The protocol ignores max_lum for PQ: the maximum is min + 10000 cd/m².
            Some(mut set) if transfer == TransferFunction::Pq => {
                set.max = set.min + 10_000.0;
                set
            }
            Some(set) => set,
            // Named transfer functions imply their own defaults (see the protocol's `transfer_function` enum).
            None => match transfer {
                TransferFunction::Pq => Luminance::PQ,
                TransferFunction::Hlg => Luminance::HLG,
                TransferFunction::Bt1886 => Luminance::BT1886,
                _ => Luminance::SDR,
            },
        };

        let (target_min, target_max) = self.mastering_luminance.unwrap_or((luminance.min, luminance.max));

        if let (Some(cll), Some(fall)) = (self.max_cll, self.max_fall) {
            if fall > cll {
                return Err(CreatorError::new(
                    ParamsError::InvalidLuminance,
                    format!("max_fall ({fall}) exceeds max_cll ({cll})"),
                ));
            }
        }
        // Version 1 only: CLL and FALL must lie within the mastering luminance range.
        for (name, value) in [("max_cll", self.max_cll), ("max_fall", self.max_fall)] {
            if let Some(v) = value {
                let v = v as f32;
                if v <= target_min || v > target_max {
                    return Err(CreatorError::new(
                        ParamsError::InvalidLuminance,
                        format!("{name} ({v}) outside the mastering luminance range ({target_min}, {target_max}]"),
                    ));
                }
            }
        }

        if !primaries_are_valid(&primaries) {
            return Ok(Created::Unsupported("degenerate primaries".into()));
        }
        if let Some(mp) = &self.mastering_primaries {
            if !primaries_are_valid(mp) {
                return Ok(Created::Unsupported("degenerate mastering display primaries".into()));
            }
        }

        let mastering = if self.mastering_primaries.is_some() || self.mastering_luminance.is_some() {
            Some(MasteringDisplay {
                primaries: self.mastering_primaries.unwrap_or(primaries),
                min_luminance: target_min,
                max_luminance: target_max,
            })
        } else {
            None
        };

        Ok(Created::Ready(ImageDescription {
            transfer,
            primaries,
            luminance,
            mastering,
            max_cll: self.max_cll.map(|v| v as f32),
            max_fall: self.max_fall.map(|v| v as f32),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{OutputColorState, SdrTransfer};

    fn srgb_builder() -> ParamsBuilder {
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Srgb)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Srgb)).unwrap();
        b
    }

    #[test]
    fn named_round_trips() {
        for tf in SUPPORTED_TFS {
            let ours = transfer_from_named(tf).expect("advertised tf is supported");
            assert_eq!(transfer_to_named(ours), Some(tf));
        }
        for p in SUPPORTED_PRIMARIES {
            let ours = primaries_from_named(p).expect("advertised primaries are supported");
            assert_eq!(primaries_to_named(&ours), Some(p));
        }
        assert_eq!(transfer_from_named(WpTf::Log100), None);
        assert_eq!(primaries_from_named(WpPrimaries::Ntsc), None);
        assert_eq!(transfer_to_named(TransferFunction::Power(2.4)), None);
    }

    #[test]
    fn chromaticity_wire_encoding() {
        let wire = encode_primaries(&Primaries::SRGB);
        assert_eq!(
            wire,
            [640_000, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000]
        );
        let back = decode_primaries(wire);
        assert_eq!(primaries_to_named(&back), Some(WpPrimaries::Srgb));
        assert_eq!(encode_min_luminance(0.2), 2000);
        assert_eq!(encode_min_luminance(0.005), 50);
        assert_eq!(encode_luminance(203.0), 203);
        assert_eq!(encode_exponent(2.4), 24_000);
    }

    #[test]
    fn primaries_validity() {
        assert!(primaries_are_valid(&Primaries::SRGB));
        assert!(primaries_are_valid(&Primaries::CIE_XYZ));
        let collinear = Primaries {
            red: Chromaticity::new(0.1, 0.1),
            green: Chromaticity::new(0.2, 0.2),
            blue: Chromaticity::new(0.3, 0.3),
            white: Chromaticity::new(0.3127, 0.3290),
        };
        assert!(!primaries_are_valid(&collinear));
        let zero_white_y = Primaries {
            white: Chromaticity::new(0.3127, 0.0),
            ..Primaries::SRGB
        };
        assert!(!primaries_are_valid(&zero_white_y));
        let nan = Primaries {
            red: Chromaticity::new(f32::NAN, 0.33),
            ..Primaries::SRGB
        };
        assert!(!primaries_are_valid(&nan));
    }

    #[test]
    fn minimal_srgb_description() {
        let created = srgb_builder().create().unwrap();
        assert_eq!(created, Created::Ready(ImageDescription::SDR_SRGB));
    }

    #[test]
    fn incomplete_set_is_an_error() {
        let mut b = ParamsBuilder::new();
        assert_eq!(b.create().unwrap_err().code, ParamsError::IncompleteSet);
        b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Srgb)).unwrap();
        assert_eq!(b.create().unwrap_err().code, ParamsError::IncompleteSet);
        b = ParamsBuilder::new();
        b.set_primaries_named(Some(WpPrimaries::Srgb)).unwrap();
        assert_eq!(b.create().unwrap_err().code, ParamsError::IncompleteSet);
    }

    #[test]
    fn already_set_errors() {
        let mut b = srgb_builder();
        assert_eq!(
            b.set_tf_named(Some(WpTf::Gamma22)).unwrap_err().code,
            ParamsError::AlreadySet
        );
        assert_eq!(b.set_tf_power(22_000).unwrap_err().code, ParamsError::AlreadySet);
        assert_eq!(
            b.set_primaries_named(Some(WpPrimaries::Bt2020)).unwrap_err().code,
            ParamsError::AlreadySet
        );
        assert_eq!(b.set_primaries([0; 8]).unwrap_err().code, ParamsError::AlreadySet);
        b.set_luminances(2000, 80, 80).unwrap();
        assert_eq!(
            b.set_luminances(2000, 80, 80).unwrap_err().code,
            ParamsError::AlreadySet
        );
        b.set_mastering_display_primaries(encode_primaries(&Primaries::SRGB))
            .unwrap();
        assert_eq!(
            b.set_mastering_display_primaries(encode_primaries(&Primaries::SRGB))
                .unwrap_err()
                .code,
            ParamsError::AlreadySet
        );
        b.set_mastering_luminance(50, 1000).unwrap();
        assert_eq!(
            b.set_mastering_luminance(50, 1000).unwrap_err().code,
            ParamsError::AlreadySet
        );
        b.set_max_cll(500).unwrap();
        assert_eq!(b.set_max_cll(500).unwrap_err().code, ParamsError::AlreadySet);
        b.set_max_fall(200).unwrap();
        assert_eq!(b.set_max_fall(200).unwrap_err().code, ParamsError::AlreadySet);
    }

    #[test]
    fn invalid_tf_and_primaries() {
        let mut b = ParamsBuilder::new();
        assert_eq!(
            b.set_tf_named(Some(WpTf::Log316)).unwrap_err().code,
            ParamsError::InvalidTf
        );
        assert_eq!(b.set_tf_named(None).unwrap_err().code, ParamsError::InvalidTf);
        assert_eq!(b.set_tf_power(9_999).unwrap_err().code, ParamsError::InvalidTf);
        assert_eq!(b.set_tf_power(100_001).unwrap_err().code, ParamsError::InvalidTf);
        b.set_tf_power(100_000).unwrap();
        assert_eq!(b.transfer, Some(TransferFunction::Power(10.0)));
        assert_eq!(
            b.set_primaries_named(Some(WpPrimaries::Pal)).unwrap_err().code,
            ParamsError::InvalidPrimariesNamed
        );
        assert_eq!(
            b.set_primaries_named(None).unwrap_err().code,
            ParamsError::InvalidPrimariesNamed
        );
    }

    #[test]
    fn invalid_luminances() {
        let mut b = srgb_builder();
        assert_eq!(
            b.set_luminances(800_000, 80, 80).unwrap_err().code,
            ParamsError::InvalidLuminance
        );
        assert_eq!(
            b.set_luminances(2000, 80, 0).unwrap_err().code,
            ParamsError::InvalidLuminance
        );
        assert_eq!(
            b.set_mastering_luminance(10_000, 1).unwrap_err().code,
            ParamsError::InvalidLuminance
        );
        // max_fall > max_cll.
        let mut b = srgb_builder();
        b.set_max_cll(100).unwrap();
        b.set_max_fall(200).unwrap();
        assert_eq!(b.create().unwrap_err().code, ParamsError::InvalidLuminance);
        // max_cll outside the (default) mastering range 0.2..=80.
        let mut b = srgb_builder();
        b.set_max_cll(500).unwrap();
        assert_eq!(b.create().unwrap_err().code, ParamsError::InvalidLuminance);
        // Within an explicit mastering range it is fine.
        let mut b = srgb_builder();
        b.set_mastering_luminance(50, 1000).unwrap();
        b.set_max_cll(500).unwrap();
        b.set_max_fall(200).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => {
                assert_eq!(d.max_cll, Some(500.0));
                assert_eq!(d.max_fall, Some(200.0));
                let m = d.mastering.unwrap();
                assert_eq!(m.primaries, Primaries::SRGB);
                assert_eq!((m.min_luminance, m.max_luminance), (0.005, 1000.0));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn pq_defaults_and_max_override() {
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::St2084Pq)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Bt2020)).unwrap();
        assert_eq!(
            b.clone().create().unwrap(),
            Created::Ready(ImageDescription::HDR_PQ_BT2020)
        );
        // max_lum is ignored for PQ: max becomes min + 10000.
        b.set_luminances(10, 500, 100).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => {
                assert_eq!(d.luminance.min, 0.001);
                assert_eq!(d.luminance.max, 0.001 + 10_000.0);
                assert_eq!(d.luminance.reference_white, 100.0);
            }
            other => panic!("unexpected {other:?}"),
        }
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Hlg)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Bt2020)).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => assert_eq!(d.luminance, Luminance::HLG),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn bt1886_defaults_follow_bt2035() {
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Bt1886)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Srgb)).unwrap();
        // 100 cd/m² is exactly the BT.1886 default maximum, so it is a valid max_cll.
        b.set_max_cll(100).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => {
                assert_eq!(d.transfer, TransferFunction::Bt1886);
                assert_eq!(d.luminance, Luminance::BT1886);
                assert_eq!(d.luminance, Luminance { min: 0.01, max: 100.0, reference_white: 100.0 });
                assert_eq!(d.max_cll, Some(100.0));
                assert_eq!(d.mastering, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        // ... whereas it exceeds the sRGB default range (80 cd/m²).
        let mut b = srgb_builder();
        b.set_max_cll(100).unwrap();
        assert_eq!(b.create().unwrap_err().code, ParamsError::InvalidLuminance);
        // Explicit luminances still win over the implied defaults.
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Bt1886)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Srgb)).unwrap();
        b.set_luminances(500, 200, 100).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => assert_eq!(d.luminance, Luminance { min: 0.05, max: 200.0, reference_white: 100.0 }),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn information_reports_the_pq_span_and_the_mastering_range() {
        // The output description of an HDR output: PQ luminances (10000 cd/m² span), the
        // display's range only as the target.
        let mastering = MasteringDisplay {
            primaries: Primaries::BT2020,
            min_luminance: 0.0001,
            max_luminance: 1015.0,
        };
        let state = OutputColorState::hdr(Some(mastering), Some(1015.0), Some(265.0), 203.0, SdrTransfer::Gamma22);
        let info = information(&state.description);
        assert_eq!(info.luminances, (50, 10_000, 203));
        assert_eq!(info.target_luminance, (1, 1015));
        assert_eq!(info.target_primaries, encode_primaries(&Primaries::BT2020));
        assert_eq!(info.primaries_named, Some(WpPrimaries::Bt2020));
        assert_eq!(info.tf_named, Some(WpTf::St2084Pq));
        assert_eq!(info.tf_power, None);
        assert_eq!(info.target_max_cll, Some(1015));
        assert_eq!(info.target_max_fall, Some(265));
        // Without mastering metadata the target is the primary volume: the same span.
        let info = information(&ImageDescription::HDR_PQ_BT2020);
        assert_eq!(info.luminances, (50, 10_000, 203));
        assert_eq!(info.target_luminance, (50, 10_000));
        assert_eq!(info.target_max_cll, None);
        // A client's PQ description with set_luminances keeps its min + 10000 span too.
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::St2084Pq)).unwrap();
        b.set_primaries_named(Some(WpPrimaries::Bt2020)).unwrap();
        b.set_luminances(10, 500, 100).unwrap();
        let Created::Ready(d) = b.create().unwrap() else {
            panic!("expected a ready description");
        };
        assert_eq!(information(&d).luminances, (10, 10_000, 100));
        // Power curves and custom primaries.
        let mut b = ParamsBuilder::new();
        b.set_tf_power(24_000).unwrap();
        b.set_primaries([640_000, 330_000, 300_000, 600_000, 150_000, 60_000, 312_700, 329_000]).unwrap();
        let Created::Ready(d) = b.create().unwrap() else {
            panic!("expected a ready description");
        };
        let info = information(&d);
        assert_eq!(info.tf_named, None);
        assert_eq!(info.tf_power, Some(24_000));
        assert_eq!(info.primaries_named, Some(WpPrimaries::Srgb));
        assert_eq!(info.luminances, (2000, 80, 80));
    }

    #[test]
    fn custom_primaries_and_degenerate_sets() {
        let mut b = ParamsBuilder::new();
        b.set_tf_power(24_000).unwrap();
        b.set_primaries(encode_primaries(&Primaries::DISPLAY_P3)).unwrap();
        match b.create().unwrap() {
            Created::Ready(d) => {
                assert_eq!(d.transfer, TransferFunction::Power(2.4));
                assert_eq!(primaries_to_named(&d.primaries), Some(WpPrimaries::DisplayP3));
            }
            other => panic!("unexpected {other:?}"),
        }
        let mut b = ParamsBuilder::new();
        b.set_tf_named(Some(WpTf::Srgb)).unwrap();
        b.set_primaries([100_000, 100_000, 200_000, 200_000, 300_000, 300_000, 312_700, 329_000])
            .unwrap();
        assert!(matches!(b.create().unwrap(), Created::Unsupported(_)));
        let mut b = srgb_builder();
        b.set_mastering_display_primaries([0; 8]).unwrap();
        assert!(matches!(b.create().unwrap(), Created::Unsupported(_)));
    }
}
