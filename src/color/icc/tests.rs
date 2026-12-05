//! ICC display profiles, on profiles written here tag by tag (and on those of the system, where
//! it has some): what the matrix and the curves of one yield, that white stays the monitor's
//! white, what is refused, and that no file makes the parser panic.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ExportMem, Texture},
    },
    utils::Rectangle,
};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    color::{
        math::{adaptation, conversion, convert_pixel, mul3, primaries_matrix, rgb_to_xyz, TfId},
        ImageDescription, OutputColorState,
    },
    config::Action,
    input::seat_tests::{Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
};

const D50: Chromaticity = Chromaticity::new(0.3457, 0.3585);

fn fixed(value: f64) -> [u8; 4] {
    ((value * 65536.0).round() as i32).to_be_bytes()
}

/// An `XYZType` tag.
fn xyz_tag(value: [f64; 3]) -> Vec<u8> {
    let mut out = b"XYZ \0\0\0\0".to_vec();
    for v in value {
        out.extend(fixed(v));
    }
    out
}

/// A `curveType` tag of one entry: a power curve.
fn curv_power(exponent: f64) -> Vec<u8> {
    let mut out = b"curv\0\0\0\0".to_vec();
    out.extend(1u32.to_be_bytes());
    out.extend(((exponent * 256.0).round() as u16).to_be_bytes());
    out
}

/// A `curveType` tag of `count` samples of `curve`.
fn curv_sampled(count: usize, curve: impl Fn(f64) -> f64) -> Vec<u8> {
    let mut out = b"curv\0\0\0\0".to_vec();
    out.extend((count as u32).to_be_bytes());
    for step in 0..count {
        let light = curve(step as f64 / (count - 1).max(1) as f64);
        out.extend(((light.clamp(0.0, 1.0) * 65535.0).round() as u16).to_be_bytes());
    }
    out
}

/// A `parametricCurveType` tag.
fn para(kind: u16, parameters: &[f64]) -> Vec<u8> {
    let mut out = b"para\0\0\0\0".to_vec();
    out.extend(kind.to_be_bytes());
    out.extend([0, 0]);
    for p in parameters {
        out.extend(fixed(*p));
    }
    out
}

/// sRGB's curve as the standard's profile writes it.
fn para_srgb() -> Vec<u8> {
    para(3, &[2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045])
}

/// A version 4 description.
fn mluc(text: &str) -> Vec<u8> {
    let units: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut out = b"mluc\0\0\0\0".to_vec();
    out.extend(1u32.to_be_bytes());
    out.extend(12u32.to_be_bytes());
    out.extend(b"enUS");
    out.extend((units.len() as u32).to_be_bytes());
    out.extend(28u32.to_be_bytes());
    out.extend(units);
    out
}

/// A version 2 description.
fn desc(text: &str) -> Vec<u8> {
    let mut out = b"desc\0\0\0\0".to_vec();
    out.extend((text.len() as u32 + 1).to_be_bytes());
    out.extend(text.as_bytes());
    out.push(0);
    out
}

/// A profile file: the header with `class`, `space` and `pcs`, the tag table and the tags.
fn file(class: &[u8; 4], space: &[u8; 4], pcs: &[u8; 4], tags: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0u8; 128];
    out[8] = 4;
    out[12..16].copy_from_slice(class);
    out[16..20].copy_from_slice(space);
    out[20..24].copy_from_slice(pcs);
    out[36..40].copy_from_slice(b"acsp");
    out.extend((tags.len() as u32).to_be_bytes());
    let mut offset = 132 + tags.len() * 12;
    for (signature, data) in tags {
        out.extend(*signature);
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in tags {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let size = out.len() as u32;
    out[0..4].copy_from_slice(&size.to_be_bytes());
    out
}

/// The colorants of a monitor with `primaries`, adapted to `white` as a profile holds them.
fn colorants(primaries: &Primaries, white: Chromaticity) -> [[f64; 3]; 3] {
    let m = mul3(&adaptation(primaries.white, white), &rgb_to_xyz(primaries));
    [0, 1, 2].map(|column| [0, 1, 2].map(|row| f64::from(m[row * 3 + column])))
}

/// The profile of a monitor with `primaries` and the curve tag `curve` on all three channels.
fn monitor(primaries: &Primaries, white: Chromaticity, curve: Vec<u8>) -> Vec<u8> {
    let [r, g, b] = colorants(primaries, white);
    file(
        b"mntr",
        b"RGB ",
        b"XYZ ",
        &[
            (b"desc", mluc("A monitor")),
            (b"rXYZ", xyz_tag(r)),
            (b"gXYZ", xyz_tag(g)),
            (b"bXYZ", xyz_tag(b)),
            (b"rTRC", curve.clone()),
            (b"gTRC", curve.clone()),
            (b"bTRC", curve),
        ],
    )
}

fn near(a: Chromaticity, b: Chromaticity, by: f32) -> bool {
    (a.x - b.x).abs() <= by && (a.y - b.y).abs() <= by
}

#[test]
fn a_profile_s_matrix_and_curves_are_the_monitor_s_primaries_and_curve() {
    // The sRGB profile: exactly sRGB, so a monitor with it is drawn as one without.
    let srgb = parse(&monitor(&Primaries::SRGB, D50, para_srgb())).unwrap();
    assert_eq!(srgb.primaries, Primaries::SRGB);
    assert_eq!(srgb.transfer, TransferFunction::Srgb);
    assert!(srgb.curve_error <= SRGB_CURVE_SNAP, "{}", srgb.curve_error);
    assert_eq!(srgb.name.as_deref(), Some("A monitor"));

    // The standard sets are told apart and are exactly themselves.
    for standard in [Primaries::DISPLAY_P3, Primaries::ADOBE_RGB, Primaries::BT2020] {
        let read = parse(&monitor(&standard, D50, curv_power(2.2))).unwrap();
        assert_eq!(read.primaries, standard);
    }
    // A monitor of its own: its primaries, to the profile's precision, with D65 as white.
    let own = Primaries {
        red: Chromaticity::new(0.672, 0.316),
        green: Chromaticity::new(0.214, 0.702),
        blue: Chromaticity::new(0.152, 0.051),
        white: Chromaticity::new(0.3127, 0.3290),
    };
    let read = parse(&monitor(&own, D50, curv_power(2.2))).unwrap().primaries;
    assert!(near(read.red, own.red, 5e-4) && near(read.green, own.green, 5e-4) && near(read.blue, own.blue, 5e-4), "{read:?}");
    assert_eq!(read.white, own.white);

    // The curves: a power curve in either spelling, sRGB's in either, and what was sampled.
    let transfer = |curve: Vec<u8>| {
        let read = parse(&monitor(&Primaries::SRGB, D50, curve)).unwrap();
        (read.transfer, read.curve_error)
    };
    assert_eq!(transfer(curv_power(2.2)).0, TransferFunction::Gamma22);
    assert_eq!(transfer(para(0, &[2.2])).0, TransferFunction::Gamma22);
    assert_eq!(transfer(para(0, &[2.4])).0, TransferFunction::Bt1886);
    assert_eq!(transfer(para(0, &[2.8])).0, TransferFunction::Gamma28);
    assert_eq!(transfer(curv_sampled(1024, srgb_eotf)).0, TransferFunction::Srgb);
    assert_eq!(transfer(curv_sampled(256, |x| x.powf(2.4))).0, TransferFunction::Bt1886);
    // A curve of its own: the power curve it is, or the one that fits it best.
    for exponent in [1.8, 2.0, 2.35, 2.6] {
        let (read, error) = transfer(para(0, &[exponent]));
        let TransferFunction::Power(power) = read else {
            panic!("{exponent}: {read:?}");
        };
        assert!((f64::from(power) - exponent).abs() < 2e-3, "{exponent}: {power}");
        assert!(error < 1e-3, "{exponent}: {error}");
        let (read, error) = transfer(curv_sampled(4096, |x| x.powf(exponent)));
        let TransferFunction::Power(power) = read else {
            panic!("{exponent}: {read:?}");
        };
        assert!((f64::from(power) - exponent).abs() < 5e-3, "{exponent} sampled: {power}");
        assert!(error < 2e-3, "{exponent} sampled: {error}");
    }
    // No curve at all (`curveType` without entries): light is the value.
    let mut identity = b"curv\0\0\0\0".to_vec();
    identity.extend(0u32.to_be_bytes());
    let (read, _) = transfer(identity);
    assert!(matches!(read, TransferFunction::Power(power) if (power - 1.0).abs() < 2e-3), "{read:?}");
    // A curve with an offset is no power curve: the closest one, and how far it is.
    let (read, error) = transfer(para(2, &[2.2, 0.9, 0.1, 0.02]));
    assert!(matches!(read, TransferFunction::Power(_)), "{read:?}");
    assert!(error > 0.01, "the fit of a curve with an offset is told to be one: {error}");
    // The parametric kinds mean what the specification says.
    let read = |tag: Vec<u8>, x: f64| {
        let bytes = file(b"mntr", b"RGB ", b"XYZ ", &[(b"rTRC", tag)]);
        Curve::read(&bytes, b"rTRC").unwrap().at(x)
    };
    let close = |a: f64, b: f64| (a - b).abs() < 1e-4;
    assert!(close(read(para(1, &[2.0, 2.0, -1.0]), 0.25), 0.0), "below -b/a: nothing");
    assert!(close(read(para(1, &[2.0, 2.0, -1.0]), 0.75), 0.25));
    assert!(close(read(para(2, &[2.0, 2.0, -1.0, 0.1]), 0.25), 0.1));
    assert!(close(read(para(2, &[2.0, 2.0, -1.0, 0.1]), 0.75), 0.35));
    assert!(close(read(para_srgb(), 0.02), 0.02 / 12.92));
    assert!(close(read(para_srgb(), 0.5), srgb_eotf(0.5)));
    assert!(close(read(para(4, &[2.0, 1.0, 0.0, 0.5, 0.2, 0.01, 0.02]), 0.1), 0.07));
    assert!(close(read(para(4, &[2.0, 1.0, 0.0, 0.5, 0.2, 0.01, 0.02]), 0.5), 0.26));
}

#[test]
fn white_is_the_monitor_s_white_whatever_its_colorants_are_adapted_to() {
    // As the specification has them (adapted to D50), and as old tools wrote them (not
    // adapted: they add up to the monitor's own white).
    for white in [D50, Chromaticity::new(0.3127, 0.3290), Chromaticity::new(0.2990, 0.3149)] {
        let read = parse(&monitor(&Primaries::DISPLAY_P3, white, curv_power(2.2))).unwrap();
        assert_eq!(read.primaries, Primaries::DISPLAY_P3, "colorants adapted to {white:?}");
    }
    // Content white is the monitor's (1, 1, 1), and a grey stays grey.
    let read = parse(&monitor(&Primaries::DISPLAY_P3, D50, curv_power(2.2))).unwrap();
    let to_monitor = primaries_matrix(&Primaries::SRGB, &read.primaries);
    for grey in [1.0f32, 0.5, 0.18] {
        let shown = mul_vec(&to_monitor, &[grey, grey, grey]);
        for channel in shown {
            assert!((channel - grey).abs() < 1e-4, "{grey}: {shown:?}");
        }
    }
    // sRGB's red is inside the wider gamut: less than all of the monitor's red, and a little
    // of the other two (the matrix from sRGB to Display P3 everybody publishes).
    let red = mul_vec(&to_monitor, &[1.0, 0.0, 0.0]);
    for (channel, expected) in red.iter().zip([0.8225, 0.0332, 0.0171]) {
        assert!((channel - expected).abs() < 1e-3, "{red:?}");
    }
}

#[test]
fn what_is_no_profile_of_an_rgb_monitor_is_refused() {
    let good = monitor(&Primaries::SRGB, D50, curv_power(2.2));
    assert!(parse(&good).is_ok());
    assert!(matches!(parse(b""), Err(IccError::NotAProfile(_))));
    assert!(matches!(parse(&good[..100]), Err(IccError::NotAProfile(_))));
    let mut unsigned = good.clone();
    unsigned[36..40].copy_from_slice(b"none");
    assert!(matches!(parse(&unsigned), Err(IccError::NotAProfile(_))));
    assert!(matches!(parse(&[0x89, b'P', b'N', b'G'].repeat(100)), Err(IccError::NotAProfile(_))));

    let tags = |curve: Vec<u8>| {
        let [r, g, b] = colorants(&Primaries::SRGB, D50);
        vec![
            (b"rXYZ", xyz_tag(r)),
            (b"gXYZ", xyz_tag(g)),
            (b"bXYZ", xyz_tag(b)),
            (b"rTRC", curve.clone()),
            (b"gTRC", curve.clone()),
            (b"bTRC", curve),
        ]
    };
    let all = tags(curv_power(2.2));
    // A printer, a CMYK space, a profile that connects through Lab.
    assert!(matches!(parse(&file(b"prtr", b"RGB ", b"XYZ ", &all)), Err(IccError::NotADisplay(_))));
    assert!(matches!(parse(&file(b"mntr", b"CMYK", b"XYZ ", &all)), Err(IccError::NotADisplay(_))));
    assert!(matches!(parse(&file(b"mntr", b"RGB ", b"Lab ", &all)), Err(IccError::NoMatrix(_))));
    // The profile of a colour space describes a monitor that shows that space.
    assert!(parse(&file(b"spac", b"RGB ", b"XYZ ", &all)).is_ok());
    // A colorant or a curve missing (a profile of lookup tables alone).
    for missing in 0..all.len() {
        let mut some = all.clone();
        some.remove(missing);
        assert!(matches!(parse(&file(b"mntr", b"RGB ", b"XYZ ", &some)), Err(IccError::NoMatrix(_))), "without tag {missing}");
    }
    // A curve of a kind that is none, a sampled one with a single sample's room for two.
    assert!(matches!(parse(&file(b"mntr", b"RGB ", b"XYZ ", &tags(para(9, &[2.2])))), Err(IccError::NoMatrix(_))));
    let mut short = b"curv\0\0\0\0".to_vec();
    short.extend(1000u32.to_be_bytes());
    short.extend([0, 0, 255, 255]);
    assert!(matches!(parse(&file(b"mntr", b"RGB ", b"XYZ ", &tags(short))), Err(IccError::NoMatrix(_))));
    // Colorants that are one colour three times, or nothing.
    let same = vec![
        (b"rXYZ", xyz_tag([0.4, 0.3, 0.2])),
        (b"gXYZ", xyz_tag([0.4, 0.3, 0.2])),
        (b"bXYZ", xyz_tag([0.4, 0.3, 0.2])),
        (b"rTRC", curv_power(2.2)),
        (b"gTRC", curv_power(2.2)),
        (b"bTRC", curv_power(2.2)),
    ];
    assert!(matches!(parse(&file(b"mntr", b"RGB ", b"XYZ ", &same)), Err(IccError::NoMatrix(_))));
    let black: Vec<_> = same.iter().map(|(signature, data)| (*signature, if signature.ends_with(b"XYZ") { xyz_tag([0.0; 3]) } else { data.clone() })).collect();
    assert!(matches!(parse(&file(b"mntr", b"RGB ", b"XYZ ", &black)), Err(IccError::NoMatrix(_))));
    // A file that is not there.
    assert!(matches!(load(Path::new("/nonexistent/skarn/monitor.icc")), Err(IccError::Io(_))));
}

#[test]
fn the_description_reads_in_both_versions_and_is_kept_short() {
    let with = |description: Vec<u8>| {
        let [r, g, b] = colorants(&Primaries::SRGB, D50);
        let bytes = file(
            b"mntr",
            b"RGB ",
            b"XYZ ",
            &[
                (b"desc", description),
                (b"rXYZ", xyz_tag(r)),
                (b"gXYZ", xyz_tag(g)),
                (b"bXYZ", xyz_tag(b)),
                (b"rTRC", curv_power(2.2)),
                (b"gTRC", curv_power(2.2)),
                (b"bTRC", curv_power(2.2)),
            ],
        );
        parse(&bytes).unwrap().name
    };
    assert_eq!(with(mluc("DELL U3223QE — calibrated")).as_deref(), Some("DELL U3223QE — calibrated"));
    assert_eq!(with(desc("An old profile")).as_deref(), Some("An old profile"));
    assert_eq!(with(mluc("  ")), None);
    assert_eq!(with(mluc(&"x".repeat(500))).map(|name| name.chars().count()), Some(120));
    assert_eq!(with(mluc("line\none\u{7}")).as_deref(), Some("lineone"));
    assert_eq!(with(b"text\0\0\0\0hello".to_vec()), None);
}

/// Cut short anywhere, or with any byte changed, a file is a profile or is refused: nothing
/// reads outside it and nothing panics.
#[test]
fn no_file_makes_the_parser_panic() {
    let good = monitor(&Primaries::DISPLAY_P3, D50, curv_sampled(64, |x| x.powf(2.2)));
    for length in 0..good.len() {
        let _ = parse(&good[..length]);
    }
    for at in 0..good.len() {
        for value in [0x00, 0x7f, 0x80, 0xff] {
            let mut bad = good.clone();
            bad[at] = value;
            if let Ok(profile) = parse(&bad) {
                assert!(profile.curve_error.is_finite(), "byte {at} = {value:#x}");
                for c in [profile.primaries.red, profile.primaries.green, profile.primaries.blue] {
                    assert!(c.x.is_finite() && c.y.is_finite(), "byte {at} = {value:#x}: {:?}", profile.primaries);
                }
            }
        }
    }
}

/// The profiles of a system that has some (Blender's, which are plain and well made).
#[test]
fn profiles_written_by_others_read_as_what_they_say() {
    let dir = Path::new("/usr/share/blender");
    let Some(dir) = std::fs::read_dir(dir).ok().and_then(|versions| {
        versions
            .filter_map(Result::ok)
            .map(|version| version.path().join("datafiles/colormanagement/icc"))
            .find(|icc| icc.is_dir())
    }) else {
        eprintln!("skipped: no profiles of another program here");
        return;
    };
    for (name, primaries, transfer) in [
        ("srgb_rec709_display.icc", Primaries::SRGB, TransferFunction::Srgb),
        ("srgb_p3d65_display.icc", Primaries::DISPLAY_P3, TransferFunction::Srgb),
        ("g24_rec2020_display.icc", Primaries::BT2020, TransferFunction::Bt1886),
        ("g24_rec709_display.icc", Primaries::SRGB, TransferFunction::Bt1886),
    ] {
        let path = dir.join(name);
        if !path.exists() {
            continue;
        }
        let profile = load(&path).unwrap_or_else(|err| panic!("{name}: {err}"));
        assert_eq!(profile.primaries, primaries, "{name}");
        assert_eq!(profile.transfer, transfer, "{name}");
        assert!(profile.curve_error < 0.004, "{name}: {}", profile.curve_error);
        assert!(profile.name.is_some(), "{name}");
    }
}

// --- Profiles in use -----------------------------------------------------------------------------

/// A profile in a file of the test's own: a monitor with `primaries` and a power curve of
/// `exponent`. The tests of other modules that need a profile take theirs from here.
pub(crate) fn written(name: &str, primaries: &Primaries, exponent: f64) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("skarn-test-icc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("monitor.icc");
    std::fs::write(&path, monitor(primaries, D50, curv_power(exponent))).unwrap();
    path
}

/// The state of an SDR screen that is told what it is: `primaries` and `transfer`.
fn screen(primaries: Primaries, transfer: TransferFunction) -> OutputColorState {
    OutputColorState {
        description: ImageDescription {
            transfer,
            primaries,
            ..ImageDescription::SDR_SRGB
        },
        ..OutputColorState::SDR
    }
}

/// What a profile is for: content is converted to the monitor's own primaries and curve, and
/// what already is in them is shown as it is.
#[test]
fn content_is_converted_to_the_monitor_s_primaries_and_curve() {
    let srgb = ImageDescription::SDR_SRGB;
    let wide = screen(Primaries::DISPLAY_P3, TransferFunction::Power(2.35));
    let to_wide = conversion(&srgb, &wide);
    assert!(!to_wide.is_identity());
    assert_eq!((to_wide.dst_tf, to_wide.dst_power), (TfId::Power, 2.35));

    // sRGB's red is less than all of the wider monitor's red and a little of its other two, in
    // light; the monitor is driven with that through its own curve.
    let red = convert_pixel(&to_wide, [1.0, 0.0, 0.0, 1.0]);
    for (channel, light) in red.iter().zip([0.8225f32, 0.0332, 0.0171]) {
        assert!((channel - light.powf(1.0 / 2.35)).abs() < 2e-3, "{red:?}");
    }
    // White is the monitor's white, and a grey the same light through the other curve: content
    // made for a 2.2 monitor on one of 2.35.
    let white = convert_pixel(&to_wide, [1.0, 1.0, 1.0, 1.0]);
    assert!(white[..3].iter().all(|channel| (channel - 1.0).abs() < 1e-4), "{white:?}");
    let grey = convert_pixel(&to_wide, [0.5, 0.5, 0.5, 1.0]);
    assert!(grey[..3].iter().all(|channel| (channel - 0.5f32.powf(2.2 / 2.35)).abs() < 1e-3), "{grey:?}");
    // Translucent content keeps its alpha, and nothing leaves [0, 1] of what the screen holds.
    let faint = convert_pixel(&to_wide, [0.25, 0.0, 0.0, 0.25]);
    assert_eq!(faint[3], 0.25);
    assert!((faint[0] - red[0] * 0.25).abs() < 1e-5, "{faint:?}");

    // What is in the monitor's own encoding is shown as it is.
    assert!(wide.is_passthrough(&wide.description));
    assert!(conversion(&wide.description, &wide).is_identity());
    // Content in the monitor's primaries with another curve: the curve alone.
    let p3 = ImageDescription {
        primaries: Primaries::DISPLAY_P3,
        ..srgb
    };
    let curve_only = conversion(&p3, &wide);
    assert!(!curve_only.is_identity());
    for (index, value) in curve_only.matrix.iter().enumerate() {
        let expected = if index % 4 == 0 { 1.0 } else { 0.0 };
        assert!((value - expected).abs() < 1e-5, "{:?}", curve_only.matrix);
    }

    // A monitor whose profile says it is sRGB is driven as one without a profile.
    assert_eq!(screen(Primaries::SRGB, TransferFunction::Srgb), OutputColorState::SDR);
    // One with sRGB's primaries and a curve of 2.4: the curve alone, and with the named curve.
    let dark = screen(Primaries::SRGB, TransferFunction::Bt1886);
    let to_dark = conversion(&srgb, &dark);
    assert_eq!(to_dark.dst_tf, TfId::Bt1886);
    let grey = convert_pixel(&to_dark, [0.5, 0.5, 0.5, 1.0]);
    assert!(grey[..3].iter().all(|channel| (channel - 0.5f32.powf(2.2 / 2.4)).abs() < 1e-3), "{grey:?}");
    // BT.1886 video on it is what it shows already; on the sRGB screen nothing changed.
    let video = ImageDescription {
        transfer: TransferFunction::Bt1886,
        ..srgb
    };
    assert!(dark.is_passthrough(&video));
    assert!(!dark.is_passthrough(&srgb));
    assert!(OutputColorState::SDR.is_passthrough(&srgb));

    // HDR content on a profiled SDR screen ends in the monitor's encoding too, white at white.
    let pq = ImageDescription::HDR_PQ_BT2020;
    let from_pq = conversion(&pq, &wide);
    assert_eq!((from_pq.dst_tf, from_pq.dst_power), (TfId::Power, 2.35));
}

/// A headless compositor without a panel.
pub(crate) fn compositor(config: &str) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    harness.state.config = crate::config::parse(&format!("[general]\npanel = false\n{config}")).unwrap();
    Some(harness)
}

/// Plugs a monitor in (`NAME=WxH@HZ[,hdr]`).
pub(crate) fn plug(harness: &mut Harness, spec: &str) {
    let spec = HeadlessOutputSpec::parse(spec).unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
}

/// A few turns of the event loop: the frames that are due are drawn and shown.
pub(crate) fn settle(harness: &mut Harness) {
    harness.state.schedule_repaint_all();
    let until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < until {
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.space.refresh();
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
    }
}

/// Runs the `configure-output` the JSON `arguments` spell.
pub(crate) fn configure(harness: &mut Harness, arguments: serde_json::Value) -> Result<(), String> {
    let action: Action = serde_json::from_value(serde_json::json!({ "configure-output": arguments })).unwrap();
    match harness.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Ok(_)) => Ok(()),
        ActionStart::Done(Err(err)) => Err(err.message),
        _ => panic!("configure-output did not finish at once"),
    }
}

/// The colour state the output `name` is in, and whether it holds a profile.
pub(crate) fn colour(harness: &Harness, name: &str) -> (OutputColorState, bool) {
    harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .find(|surface| surface.output.name() == name)
        .map(|surface| (surface.color.state, surface.color.profile.is_some()))
        .unwrap_or_else(|| panic!("{name} is on"))
}

/// A frame as an output shows it: width, height, format and bytes.
pub(crate) type Frame = (i32, i32, Fourcc, Vec<u8>);

/// What the output `name` shows: its framebuffer.
pub(crate) fn shown(harness: &mut Harness, name: &str) -> Frame {
    let device = harness
        .state
        .backend
        .devices
        .values_mut()
        .find(|device| device.surfaces.values().any(|surface| surface.output.name() == name))
        .unwrap_or_else(|| panic!("{name} is on"));
    let sink = device
        .surfaces
        .values()
        .find(|surface| surface.output.name() == name)
        .and_then(|surface| surface.sink.headless())
        .expect("a headless output");
    let (target, format) = (sink.target.clone(), sink.format);
    let size = target.size();
    let mapping = device
        .renderer
        .copy_texture(&target, Rectangle::from_size(size), format)
        .expect("a readback");
    let bytes = device.renderer.map_texture(&mapping).expect("mapped").to_vec();
    (size.w, size.h, format, bytes)
}

/// How many pixels of an 8-bit frame are within `by` of the red, green and blue `rgb`.
pub(crate) fn count(frame: &Frame, rgb: [u8; 3], by: u8) -> usize {
    let (_, _, format, bytes) = frame;
    bytes
        .chunks_exact(4)
        .filter(|pixel| {
            let shown = match format {
                Fourcc::Argb8888 | Fourcc::Xrgb8888 => [pixel[2], pixel[1], pixel[0]],
                Fourcc::Abgr8888 | Fourcc::Xbgr8888 => [pixel[0], pixel[1], pixel[2]],
                other => panic!("not an 8-bit target: {other:?}"),
            };
            shown.iter().zip(rgb).all(|(shown, wanted)| shown.abs_diff(wanted) <= by)
        })
        .count()
}

const RED: [u8; 4] = [0, 0, 255, 255];

/// The window's worth of pixels a colour has to cover to be the window's.
const WINDOW: usize = 100 * 80 / 2;

#[test]
fn a_screen_with_a_profile_shows_content_in_the_monitor_s_own_colours() {
    let _watchdog = Watchdog::new("a_screen_with_a_profile_shows_content_in_the_monitor_s_own_colours");
    let profile = written("screen", &Primaries::DISPLAY_P3, 2.35);
    let profile = profile.to_string_lossy().into_owned();
    let Some(mut harness) = compositor(&format!("[outputs.\"DP-1\"]\nicc_profile = \"{profile}\"\n")) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);

    // The screen is in the profile's encoding: SDR, the monitor's primaries, its curve.
    let (state, held) = colour(&harness, "DP-1");
    assert!(held);
    assert!(!state.is_hdr());
    assert_eq!(state.description.primaries, Primaries::DISPLAY_P3);
    // The exponent as the profile holds it: 2.35 in 8.8 fixed point.
    let exponent = 602.0 / 256.0;
    assert!(
        matches!(state.description.transfer, TransferFunction::Power(p) if (f64::from(p) - exponent).abs() < 1e-3),
        "{:?}",
        state.description.transfer
    );
    // sRGB's red, as this monitor has to be driven to show it: 0.8225, 0.0332 and 0.0171 of its
    // three primaries in light, through its curve.
    let own = [0.8225f64, 0.0332, 0.0171].map(|light| (light.powf(1.0 / exponent) * 255.0).round() as u8);
    assert_eq!(own, [235, 60, 45]);
    let frame = shown(&mut harness, "DP-1");
    assert!(count(&frame, own, 1) >= WINDOW, "the window is not shown in the monitor's own red");
    assert_eq!(count(&frame, [255, 0, 0], 8), 0, "red is shown as on an sRGB monitor");

    // It ends while the session runs, and the screen is an sRGB one again.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "clear": ["icc_profile"] })).unwrap();
    settle(&mut harness);
    let (state, held) = colour(&harness, "DP-1");
    assert!(!held);
    assert_eq!(state.description, ImageDescription::SDR_SRGB);
    let frame = shown(&mut harness, "DP-1");
    assert!(count(&frame, [255, 0, 0], 0) >= WINDOW, "the window is not shown as it is");
    assert_eq!(count(&frame, own, 1), 0);

    // And begins while it runs.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "icc_profile": profile })).unwrap();
    settle(&mut harness);
    assert!(colour(&harness, "DP-1").1);
    let frame = shown(&mut harness, "DP-1");
    assert!(count(&frame, own, 1) >= WINDOW);
    assert_eq!(count(&frame, [255, 0, 0], 8), 0);

    // What is no profile is refused, and the screen stays as it is.
    let other = Path::new(&profile).with_file_name("something-else.icc");
    std::fs::write(&other, b"nothing of the kind").unwrap();
    for bad in [other.to_string_lossy().into_owned(), "monitor.icc".to_owned(), "/nowhere/monitor.icc".to_owned()] {
        let refused = configure(&mut harness, serde_json::json!({ "output": "DP-1", "icc_profile": bad })).unwrap_err();
        assert!(refused.contains("icc_profile"), "{refused}");
    }
    settle(&mut harness);
    assert_eq!(colour(&harness, "DP-1").0, state_with_profile(&harness, &profile));
    assert!(count(&shown(&mut harness, "DP-1"), own, 1) >= WINDOW);
}

/// The state a screen with the profile in the file `profile` is in.
fn state_with_profile(harness: &Harness, profile: &str) -> OutputColorState {
    let read = load(Path::new(profile)).unwrap();
    let (state, _) = colour(harness, "DP-1");
    OutputColorState {
        description: ImageDescription {
            transfer: read.transfer,
            primaries: read.primaries,
            ..ImageDescription::SDR_SRGB
        },
        ..state
    }
}

/// The rule for HDR: a profile is the encoding of the SDR framebuffer and nothing of a screen in
/// HDR mode, which is driven by its HDR metadata. Its frames are the same bytes with the profile
/// and without.
#[test]
fn a_profile_changes_nothing_of_a_screen_in_hdr_mode() {
    let _watchdog = Watchdog::new("a_profile_changes_nothing_of_a_screen_in_hdr_mode");
    let profile = written("hdr-screen", &Primaries::DISPLAY_P3, 2.35);
    let profile = profile.to_string_lossy().into_owned();
    let Some(mut harness) = compositor(&format!("[outputs.\"DP-1\"]\nhdr = \"on\"\nicc_profile = \"{profile}\"\n")) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60,hdr");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    settle(&mut harness);
    let (with_state, held) = colour(&harness, "DP-1");
    if !with_state.is_hdr() {
        eprintln!("skipped: the renderer cannot draw an HDR target here");
        return;
    }
    // The profile was read and is kept for SDR mode; the HDR state has nothing of it.
    assert!(held);
    assert_eq!(with_state.description.transfer, TransferFunction::Pq);
    assert_eq!(with_state.description.primaries, Primaries::BT2020);
    let with = shown(&mut harness, "DP-1");
    assert_eq!(with.2, Fourcc::Abgr16161616f);

    configure(&mut harness, serde_json::json!({ "output": "DP-1", "clear": ["icc_profile"] })).unwrap();
    settle(&mut harness);
    settle(&mut harness);
    let (without_state, held) = colour(&harness, "DP-1");
    assert!(!held);
    assert_eq!(without_state, with_state);
    let without = shown(&mut harness, "DP-1");
    assert!(with.3 == without.3, "the HDR screen's frame changed with the profile");

    // And back, by the action.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "icc_profile": profile })).unwrap();
    settle(&mut harness);
    settle(&mut harness);
    assert!(colour(&harness, "DP-1").1);
    assert_eq!(colour(&harness, "DP-1").0, with_state);
    assert!(shown(&mut harness, "DP-1").3 == with.3, "the HDR screen's frame changed with the profile");
}
