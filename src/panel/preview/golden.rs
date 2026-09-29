//! The goldens of the panel's `--ui-preview` scenes (04 §2.5 item 3 and 4, contract A12).
//!
//! Every SDR render of a panel scene is compared with `tests/golden/panel/<scene>-<scale>x.png`,
//! cropped to what the scene draws (the union of its own primitives' rectangles, so the flat
//! stand-in desktop is not stored). PQ is covered by the CPU model, not by goldens.
//!
//! What a golden may depend on is what the fixture bundles and the fonts: the goldens record the
//! digest of the fonts the panel resolves and the cosmic-text version in `manifest.json`, and the
//! comparison is **skipped with one line** when either differs from the running machine's
//! (`SKARN_PREVIEW_STRICT=1` turns the skip into a failure). Theme icons are the machine's, not
//! the fixture's (the fixture's apps have no installed icon and a machine with a theme draws
//! them), so every icon primitive's rectangle is left out of the comparison.
//!
//! `--bless` rewrites the PNGs and the manifest from this run; `--golden-dir <dir>` moves them.

use std::{
    cell::RefCell,
    error::Error,
    fs,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use cosmic_text::Family;
use smithay::utils::{Logical, Physical, Point, Rectangle, Scale};

use crate::{
    decor::{physical_rect, Decorations},
    panel::config::PanelConfig,
    ui::{
        kit::{grow, widget_id, Frame, Prim},
        preview::{PreviewOutput, Report},
    },
};

/// Bumped by whoever changes the fixture so much that every golden is stale.
const FIXTURE_VERSION: u32 = 1;

/// A channel differing by more than this makes a pixel differ.
const CHANNEL_TOLERANCE: u8 = 2;
/// More than this share of the compared pixels differing fails a scene.
const MAX_DIFFERING: f64 = 0.002;
/// Any pixel differing by more than this fails a scene.
const MAX_CHANNEL_DIFF: u8 = 48;
/// How far a shadow may reach past its box, logical pixels (the crop keeps it).
const CROP_MARGIN: i32 = 32;

/// What `--ui-preview` was asked about the goldens.
struct Options {
    bless: bool,
    dir: PathBuf,
    strict: bool,
}

static OPTIONS: OnceLock<(bool, Option<PathBuf>)> = OnceLock::new();

/// Records `--bless` and `--golden-dir` (called by `main` before the preview runs).
pub(crate) fn configure(bless: bool, dir: Option<PathBuf>) {
    let _ = OPTIONS.set((bless, dir));
}

fn options() -> Options {
    let (bless, dir) = OPTIONS.get().cloned().unwrap_or_default();
    Options {
        bless,
        dir: dir.unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/panel")),
        strict: std::env::var_os("SKARN_PREVIEW_STRICT").is_some_and(|value| value != "0" && !value.is_empty()),
    }
}

/// What the goldens were made with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Manifest {
    font_sha256: String,
    cosmic_text: String,
    fixture_version: u32,
}

impl Manifest {
    fn to_json(&self) -> String {
        let value = serde_json::json!({
            "font_sha256": self.font_sha256,
            "cosmic_text": self.cosmic_text,
            "fixture_version": self.fixture_version,
        });
        let mut text = serde_json::to_string_pretty(&value).unwrap_or_default();
        text.push('\n');
        text
    }

    fn parse(text: &str) -> Option<Manifest> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        Some(Manifest {
            font_sha256: value.get("font_sha256")?.as_str()?.to_owned(),
            cosmic_text: value.get("cosmic_text")?.as_str()?.to_owned(),
            fixture_version: u32::try_from(value.get("fixture_version")?.as_u64()?).ok()?,
        })
    }
}

/// The cosmic-text version this binary was built with, from the lock file (the crate has no
/// constant for it).
fn cosmic_text_version() -> String {
    let lock = include_str!("../../../Cargo.lock");
    let mut lines = lock.lines();
    while let Some(line) = lines.next() {
        if line == "name = \"cosmic-text\"" {
            if let Some(version) = lines.next().and_then(|l| l.strip_prefix("version = \"")) {
                return version.trim_end_matches('"').to_owned();
            }
        }
    }
    "unknown".to_owned()
}

/// What to do with the goldens in this run.
enum Mode {
    /// Compare.
    Check,
    /// Write.
    Bless,
    /// The goldens were made with other fonts: only the model and damage checks decide.
    Skip(String),
}

/// A render waiting for its model check, which knows the frames to crop and mask by.
struct Pending {
    name: String,
    output_size: (i32, i32),
    pixels: Vec<u8>,
}

struct State {
    options: Options,
    mode: Mode,
    fingerprint: Manifest,
    pending: Vec<Pending>,
    compared: usize,
    written: usize,
    bytes: u64,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Starts a run: reads the manifest and decides whether goldens are compared, written or skipped.
pub(crate) fn begin(deco: &mut Decorations) -> Result<(), Box<dyn Error>> {
    let options = options();
    let panel = PanelConfig::default();
    let font_sha256 = deco
        .text_renderer()
        .map(|text| {
            let glyphs = text.glyphs_family(&panel.font);
            let mut families = vec![Family::Name(panel.font.as_str()), Family::SansSerif, Family::Monospace];
            if let Some(glyphs) = glyphs.as_deref() {
                families.push(Family::Name(glyphs));
            }
            text.font_digest(&families)
        })
        .unwrap_or_else(|| "no fonts".to_owned());
    let fingerprint = Manifest {
        font_sha256,
        cosmic_text: cosmic_text_version(),
        fixture_version: FIXTURE_VERSION,
    };
    let mode = if options.bless {
        fs::create_dir_all(&options.dir).map_err(|err| format!("cannot create {}: {err}", options.dir.display()))?;
        // A scene that is gone must not leave its golden behind.
        for entry in fs::read_dir(&options.dir)?.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "png") {
                fs::remove_file(entry.path())?;
            }
        }
        Mode::Bless
    } else {
        match fs::read_to_string(options.dir.join("manifest.json"))
            .ok()
            .and_then(|t| Manifest::parse(&t))
        {
            None => Mode::Skip(format!("no manifest in {}; run --bless", options.dir.display())),
            Some(stored) if stored.font_sha256 != fingerprint.font_sha256 => {
                Mode::Skip("font differs; run --bless".to_owned())
            }
            Some(stored) if stored.cosmic_text != fingerprint.cosmic_text => {
                Mode::Skip("cosmic-text differs; run --bless".to_owned())
            }
            Some(_) => Mode::Check,
        }
    };
    STATE.with(|state| {
        *state.borrow_mut() = Some(State {
            options,
            mode,
            fingerprint,
            pending: Vec::new(),
            compared: 0,
            written: 0,
            bytes: 0,
        })
    });
    Ok(())
}

/// A scene's PNG was written: keeps its pixels for the model check that follows it (SDR only).
pub(crate) fn rendered(name: &str, output: &PreviewOutput, pixels: &[u8]) {
    if output.color.is_hdr() {
        return;
    }
    STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.pending.push(Pending {
                name: name.to_owned(),
                output_size: (output.size.w, output.size.h),
                pixels: pixels.to_vec(),
            });
        }
    });
}

/// The model check of `name` ran over `frames`: the golden of the render kept for it is checked
/// (or written) cropped to those frames and without their icons.
pub(crate) fn checked(
    report: &mut Report,
    name: &str,
    output: &PreviewOutput,
    frames: &[(&Frame, Point<i32, Logical>)],
) {
    let pending = STATE.with(|state| {
        let mut state = state.borrow_mut();
        let state = state.as_mut()?;
        let at = state.pending.iter().position(|p| p.name == name)?;
        Some(state.pending.remove(at))
    });
    // Renders before it that no check named are judged whole.
    flush(report);
    if let Some(pending) = pending {
        let scale = Scale::from(output.scale);
        let (crop, masks) = crop_and_masks(output, frames, scale);
        judge(report, pending, crop, &masks);
    }
}

/// A render nobody modelled (its check named it otherwise): the whole picture, nothing masked.
pub(crate) fn flush(report: &mut Report) {
    let pending = STATE.with(|state| {
        state
            .borrow_mut()
            .as_mut()
            .map(|state| std::mem::take(&mut state.pending))
    });
    for pending in pending.unwrap_or_default() {
        let full = Rectangle::new((0, 0).into(), (pending.output_size.0, pending.output_size.1).into());
        judge(report, pending, full, &[]);
    }
}

/// Ends a run: writes the manifest when blessing, says once that goldens were skipped.
pub(crate) fn finish(report: &mut Report) -> Result<(), Box<dyn Error>> {
    flush(report);
    let Some(state) = STATE.with(|state| state.borrow_mut().take()) else {
        return Ok(());
    };
    match &state.mode {
        Mode::Bless => {
            fs::write(state.options.dir.join("manifest.json"), state.fingerprint.to_json())?;
            println!(
                "blessed {} goldens ({} KiB) into {}",
                state.written,
                state.bytes / 1024,
                state.options.dir.display()
            );
        }
        Mode::Skip(reason) => {
            println!("goldens skipped: {reason}");
            report.check(
                "panel goldens: compared",
                !state.options.strict,
                format!("skipped ({reason}); SKARN_PREVIEW_STRICT is {}", state.options.strict),
            );
        }
        Mode::Check => {
            report.check(
                "panel goldens: compared",
                state.compared > 0,
                format!("{} scenes compared", state.compared),
            );
        }
    }
    Ok(())
}

/// The golden's file name for the render `name` (`panel-bar-1.5x-sdr` is `panel-bar-1.5x.png`).
fn golden_file(name: &str) -> String {
    format!("{}.png", name.strip_suffix("-sdr").unwrap_or(name))
}

fn judge(report: &mut Report, pending: Pending, crop: Rectangle<i32, Physical>, masks: &[Rectangle<i32, Physical>]) {
    let (options_dir, mode_is) = STATE.with(|state| {
        let state = state.borrow();
        let state = state.as_ref().expect("begun");
        (
            state.options.dir.clone(),
            match state.mode {
                Mode::Bless => 1,
                Mode::Check => 2,
                Mode::Skip(_) => 0,
            },
        )
    });
    let path = options_dir.join(golden_file(&pending.name));
    let cropped = Picture::crop(&pending.pixels, pending.output_size, crop);
    match mode_is {
        1 => match write_golden(&path, &cropped) {
            Ok(bytes) => STATE.with(|state| {
                if let Some(state) = state.borrow_mut().as_mut() {
                    state.written += 1;
                    state.bytes += bytes;
                }
            }),
            Err(err) => report.check(&format!("{}: golden", pending.name), false, err),
        },
        2 => {
            let name = format!("{}: golden", pending.name);
            match read_golden(&path) {
                Err(err) => report.check(&name, false, format!("{err}; run --bless")),
                Ok(golden) => {
                    // The masks are relative to the crop.
                    let local: Vec<_> = masks
                        .iter()
                        .map(|mask| Rectangle::new(mask.loc - crop.loc, mask.size))
                        .collect();
                    match compare(&golden, &cropped, &local) {
                        Err(err) => report.check(&name, false, err),
                        Ok(diff) => report.check(
                            &name,
                            diff.differing as f64 <= MAX_DIFFERING * diff.compared as f64
                                && diff.max <= MAX_CHANNEL_DIFF,
                            format!(
                                "{} of {} pixels differ, largest step {}",
                                diff.differing, diff.compared, diff.max
                            ),
                        ),
                    }
                    STATE.with(|state| {
                        if let Some(state) = state.borrow_mut().as_mut() {
                            state.compared += 1;
                        }
                    });
                }
            }
        }
        _ => {}
    }
}

/// The union of the scene's own primitives (the stand-in desktop is the frame whose first
/// primitive belongs to the `backdrop` widget) with a margin for shadows, clamped to the output,
/// and the physical rectangles of the icons in it. A scene with no frame of its own is whole.
fn crop_and_masks(
    output: &PreviewOutput,
    frames: &[(&Frame, Point<i32, Logical>)],
    scale: Scale<f64>,
) -> (Rectangle<i32, Physical>, Vec<Rectangle<i32, Physical>>) {
    let backdrop = widget_id("backdrop");
    let whole = Rectangle::new((0, 0).into(), (output.size.w, output.size.h).into());
    let mut union: Option<Rectangle<i32, Physical>> = None;
    let mut masks = Vec::new();
    for (frame, origin) in frames {
        if frame.prims.first().is_some_and(|prim| prim.key().0 == backdrop) {
            continue;
        }
        for prim in &frame.prims {
            let area = physical_rect(*origin, grow(prim.rect(), CROP_MARGIN), scale);
            union = Some(union.map_or(area, |sum| sum.merge(area)));
            if matches!(prim, Prim::Icon { .. }) {
                masks.push(physical_rect(*origin, grow(prim.rect(), 1), scale));
            }
        }
    }
    let crop = union.and_then(|area| area.intersection(whole)).unwrap_or(whole);
    (crop, masks)
}

/// A picture of 8-bit RGB rows.
struct Picture {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

impl Picture {
    /// The `crop` of a readback of `size` (ARGB8888, little-endian: B, G, R, A per pixel).
    fn crop(pixels: &[u8], size: (i32, i32), crop: Rectangle<i32, Physical>) -> Picture {
        let (width, height) = (crop.size.w.max(0) as usize, crop.size.h.max(0) as usize);
        let stride = size.0 as usize * 4;
        let mut rgb = Vec::with_capacity(width * height * 3);
        for y in 0..height {
            let row = (crop.loc.y as usize + y) * stride;
            for x in 0..width {
                let at = row + (crop.loc.x as usize + x) * 4;
                rgb.extend_from_slice(&[pixels[at + 2], pixels[at + 1], pixels[at]]);
            }
        }
        Picture { width, height, rgb }
    }
}

struct Diff {
    compared: usize,
    differing: usize,
    max: u8,
}

/// `now` against `golden` outside `masks` (in the picture's own coordinates).
fn compare(golden: &Picture, now: &Picture, masks: &[Rectangle<i32, Physical>]) -> Result<Diff, String> {
    if (golden.width, golden.height) != (now.width, now.height) {
        return Err(format!(
            "the scene is {}x{}, the golden {}x{}",
            now.width, now.height, golden.width, golden.height
        ));
    }
    let masked = |x: usize, y: usize| {
        let p = Point::<i32, Physical>::from((x as i32, y as i32));
        masks.iter().any(|mask| mask.contains(p))
    };
    let mut diff = Diff {
        compared: 0,
        differing: 0,
        max: 0,
    };
    for y in 0..now.height {
        for x in 0..now.width {
            if masked(x, y) {
                continue;
            }
            let at = (y * now.width + x) * 3;
            let step = (0..3)
                .map(|c| golden.rgb[at + c].abs_diff(now.rgb[at + c]))
                .max()
                .unwrap_or(0);
            diff.compared += 1;
            diff.max = diff.max.max(step);
            if step > CHANNEL_TOLERANCE {
                diff.differing += 1;
            }
        }
    }
    Ok(diff)
}

fn write_golden(path: &Path, picture: &Picture) -> Result<u64, Box<dyn Error>> {
    let file = fs::File::create(path).map_err(|err| format!("cannot create {}: {err}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), picture.width as u32, picture.height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::High);
    encoder.set_filter(png::Filter::Adaptive);
    encoder.write_header()?.write_image_data(&picture.rgb)?;
    Ok(fs::metadata(path)?.len())
}

fn read_golden(path: &Path) -> Result<Picture, String> {
    let file = fs::File::open(path).map_err(|err| format!("no golden {}: {err}", path.display()))?;
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .map_err(|err| format!("{}: {err}", path.display()))?;
    let mut data = vec![0; reader.output_buffer_size().ok_or("golden too large")?];
    let info = reader
        .next_frame(&mut data)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if info.color_type != png::ColorType::Rgb || info.bit_depth != png::BitDepth::Eight {
        return Err(format!("{} is not 8-bit RGB", path.display()));
    }
    data.truncate(info.buffer_size());
    Ok(Picture {
        width: info.width as usize,
        height: info.height as usize,
        rgb: data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(width: usize, height: usize, value: u8) -> Picture {
        Picture {
            width,
            height,
            rgb: vec![value; width * height * 3],
        }
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn crop_reads_bgra_as_rgb() {
        // 2 x 2 output; the crop is the right column.
        let pixels = [
            1, 2, 3, 255, 10, 20, 30, 255, //
            4, 5, 6, 255, 40, 50, 60, 255,
        ];
        let picture = Picture::crop(&pixels, (2, 2), rect(1, 0, 1, 2));
        assert_eq!((picture.width, picture.height), (1, 2));
        assert_eq!(picture.rgb, [30, 20, 10, 60, 50, 40]);
    }

    #[test]
    fn tolerance_share_and_masks() {
        let golden = flat(100, 10, 100);
        let mut now = flat(100, 10, 101);
        let diff = compare(&golden, &now, &[]).unwrap();
        assert_eq!((diff.differing, diff.max), (0, 1), "within the channel tolerance");
        // One pixel far off: counted, and the largest step is reported.
        now.rgb[0] = 200;
        let diff = compare(&golden, &now, &[]).unwrap();
        assert_eq!((diff.differing, diff.max, diff.compared), (1, 100, 1000));
        // A mask over it leaves it out.
        let diff = compare(&golden, &now, &[rect(0, 0, 2, 2)]).unwrap();
        assert_eq!((diff.differing, diff.max, diff.compared), (0, 1, 1000 - 4));
        assert!(compare(&golden, &flat(99, 10, 100), &[]).is_err(), "sizes must agree");
    }

    #[test]
    fn png_round_trips() {
        let dir = std::env::temp_dir().join(format!("skarn-golden-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut picture = flat(7, 5, 30);
        picture.rgb[10] = 250;
        let path = dir.join("scene.png");
        write_golden(&path, &picture).unwrap();
        let back = read_golden(&path).unwrap();
        assert_eq!((back.width, back.height, &back.rgb), (7, 5, &picture.rgb));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_round_trips_and_names() {
        let manifest = Manifest {
            font_sha256: "ab".into(),
            cosmic_text: "0.15.0".into(),
            fixture_version: 1,
        };
        assert_eq!(Manifest::parse(&manifest.to_json()), Some(manifest));
        assert_eq!(golden_file("panel-bar-1.5x-sdr"), "panel-bar-1.5x.png");
        assert!(cosmic_text_version().starts_with("0."), "found in the lock file");
    }
}
