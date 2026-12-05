//! From stills to the image a screenshot delivers (03 §4.3–4.5): the export grid a region is
//! exported on, the crop or GPU composition of the stills onto it, and the readback of the result
//! in strips.
//!
//! # The export grid (SH-17)
//!
//! A region is exported at the largest scale of the outputs it touches, lowered only when a side
//! would exceed the longest image the renderer draws. Its pixel grid is anchored at one output of
//! that scale, the one holding most of the region, so that output's part is its still's pixels
//! 1:1: bit-exact, whatever the fractional scale. [`export_grid`] is normative and its tests pin
//! every step; the editor keeps its selection on the same grid ([`snap_region`]).
//!
//! # Crop or compose
//!
//! A region inside one output, not lowered, is read straight out of that output's still: nothing
//! is rendered. Anything else is composed on the GPU ([`compose`]): every still drawn as a
//! [`PhysicalTexture`] onto the physical rectangle its output covers on the grid, over opaque
//! black; the anchor's is 1:1, the others are resampled by the sampler (linear when scaling up,
//! as mirrors are).
//!
//! # Readback (SH-18)
//!
//! The image comes back in strips of at most [`STRIP_BYTES`], each its own asynchronous copy
//! with its own `sync_file`, watched by the event loop; one strip is copied per ready fence, so
//! the main thread never waits on the GPU and never copies more than a strip per event.

use std::{ops::Range, os::fd::OwnedFd};

use skarn_ipc::ErrorCode;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::Id,
            sync::SyncPoint,
            Bind, Color32F, ExportMem, Offscreen, Renderer, Texture,
        },
    },
    utils::{Buffer, Logical, Physical, Rectangle, Size, Transform},
};

use crate::{
    backend::render_elements::{ColorManaged, PhysicalTexture, SkarnRenderElement},
    color::{math::Conversion, ImageDescription, OutputColorState},
    render::{PendingReadback, VulkanError, VulkanRenderer, VulkanTexture, VulkanTextureMapping},
    screenshot::png::{HdrImage, RgbaImage},
};

/// An output as the grid sees it: its area in the global layout and its scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridOutput {
    pub area: Rectangle<i32, Logical>,
    pub scale: f64,
}

/// The pixel grid a region is exported on (SH-17).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExportGrid {
    /// Pixels per logical pixel.
    pub scale: f64,
    /// The index (into the outputs given) of the output whose grid this is.
    pub anchor: usize,
    /// The image's top-left corner in the anchor's pixels (may be negative or past its edge).
    pub left: i32,
    pub top: i32,
    /// The image's size.
    pub size: Size<i32, Physical>,
    /// The scale was lowered to fit the longest side: nothing is 1:1.
    pub lowered: bool,
}

impl ExportGrid {
    /// The region as exported: the grid's edges in the global layout.
    pub fn region(&self, outputs: &[GridOutput]) -> Rectangle<f64, Logical> {
        let origin = outputs[self.anchor].area.loc.to_f64();
        Rectangle::new(
            (
                origin.x + f64::from(self.left) / self.scale,
                origin.y + f64::from(self.top) / self.scale,
            )
                .into(),
            (f64::from(self.size.w) / self.scale, f64::from(self.size.h) / self.scale).into(),
        )
    }

    /// Where the output `index` lands on the grid, in the image's pixels: its whole still of
    /// `still` pixels, scaled from its own scale to the grid's. The anchor's lands 1:1 unless the
    /// grid was lowered.
    pub fn placement(
        &self,
        outputs: &[GridOutput],
        index: usize,
        still: Size<i32, Physical>,
    ) -> Rectangle<i32, Physical> {
        let anchor = outputs[self.anchor].area.loc;
        let output = outputs[index];
        let x = round((f64::from(output.area.loc.x) - f64::from(anchor.x)) * self.scale) - self.left;
        let y = round((f64::from(output.area.loc.y) - f64::from(anchor.y)) * self.scale) - self.top;
        let w = round(f64::from(still.w) * self.scale / output.scale);
        let h = round(f64::from(still.h) * self.scale / output.scale);
        Rectangle::new((x, y).into(), (w, h).into())
    }
}

/// Rounds half away from zero (`f64::round`), to a pixel.
fn round(value: f64) -> i32 {
    value.round() as i32
}

/// The area of the intersection of `a` and `b`; 0 when they do not overlap.
fn overlap(a: Rectangle<f64, Logical>, b: Rectangle<f64, Logical>) -> f64 {
    let w = (a.loc.x + a.size.w).min(b.loc.x + b.size.w) - a.loc.x.max(b.loc.x);
    let h = (a.loc.y + a.size.h).min(b.loc.y + b.size.h) - a.loc.y.max(b.loc.y);
    if w > 0.0 && h > 0.0 {
        w * h
    } else {
        0.0
    }
}

/// The grid `region` (global logical) is exported on over `outputs` (space order), with no side
/// longer than `max_side` (`min(renderer.max_target_side(), 16384)`), per 03 §4.3:
///
/// 1. the outputs the region overlaps; none, or a region narrower or lower than one logical
///    pixel, is `invalid-region`;
/// 2. the largest scale among them; the anchor is the output of that scale holding most of the
///    region, the first in space order on a tie;
/// 3. lowered to `max_side / longest side` when the longest side would not fit;
/// 4. the edges rounded half away from zero on the anchor's pixel grid; an empty side is
///    `invalid-region`.
pub fn export_grid(
    region: Rectangle<f64, Logical>,
    outputs: &[GridOutput],
    max_side: i32,
) -> Result<ExportGrid, ErrorCode> {
    if !(region.size.w >= 1.0 && region.size.h >= 1.0) {
        return Err(ErrorCode::InvalidRegion);
    }
    let touched: Vec<(usize, f64)> = outputs
        .iter()
        .enumerate()
        .map(|(index, output)| (index, overlap(region, output.area.to_f64())))
        .filter(|(_, area)| *area > 0.0)
        .collect();
    let mut scale = touched
        .iter()
        .map(|(index, _)| outputs[*index].scale)
        .fold(f64::NAN, f64::max);
    if scale.is_nan() {
        return Err(ErrorCode::InvalidRegion);
    }
    let mut anchor: Option<(usize, f64)> = None;
    for (index, area) in &touched {
        // Strictly more: the first in space order wins a tie.
        let better = match anchor {
            None => true,
            Some((_, best)) => *area > best,
        };
        if outputs[*index].scale == scale && better {
            anchor = Some((*index, *area));
        }
    }
    let (anchor, _) = anchor.expect("an output of the largest scale");
    let longest = region.size.w.max(region.size.h);
    let mut lowered = false;
    if longest * scale > f64::from(max_side) {
        scale = f64::from(max_side) / longest;
        lowered = true;
    }
    let origin = outputs[anchor].area.loc.to_f64();
    let px = |value: f64, origin: f64| round((value - origin) * scale);
    let left = px(region.loc.x, origin.x);
    let right = px(region.loc.x + region.size.w, origin.x);
    let top = px(region.loc.y, origin.y);
    let bottom = px(region.loc.y + region.size.h, origin.y);
    // Rounding both edges could make a lowered side one pixel longer than the limit.
    let size: Size<i32, Physical> = ((right - left).min(max_side), (bottom - top).min(max_side)).into();
    if size.w < 1 || size.h < 1 {
        return Err(ErrorCode::InvalidRegion);
    }
    Ok(ExportGrid {
        scale,
        anchor,
        left,
        top,
        size,
        lowered,
    })
}

/// `region` with its edges moved onto its export grid: what the editor keeps its selection as,
/// so what it shows is what is exported. Snapping a snapped region changes nothing. `None` where
/// [`export_grid`] fails.
#[allow(dead_code)] // The editor's selection (SHOT.7).
pub fn snap_region(
    region: Rectangle<f64, Logical>,
    outputs: &[GridOutput],
    max_side: i32,
) -> Option<Rectangle<f64, Logical>> {
    export_grid(region, outputs, max_side)
        .ok()
        .map(|grid| grid.region(outputs))
}

/// Composes `stills` (each with the index of its output in `outputs`, in space order) onto
/// `grid`: a new `Abgr8888` texture of the grid's size, opaque black where no still is, drawn in
/// [`OutputColorState::SDR`] (the stills are sRGB, so every draw is a passthrough). The
/// renderer's colour state is put back afterwards. Returns the texture and the render's sync
/// point; the stills may be dropped at once (the frame keeps what it samples).
pub(crate) fn compose(
    renderer: &mut VulkanRenderer,
    grid: &ExportGrid,
    outputs: &[GridOutput],
    stills: &[(usize, &VulkanTexture)],
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    let parts: Vec<Part<'_>> = stills
        .iter()
        .map(|(index, texture)| (*index, *texture, ImageDescription::SDR_SRGB))
        .collect();
    compose_in(renderer, grid, outputs, &parts, OutputColorState::SDR, Fourcc::Abgr8888)
}

/// A picture of an output for the composition: the output's index, the texture and what its
/// pixels are.
pub(crate) type Part<'a> = (usize, &'a VulkanTexture, ImageDescription);

/// The HDR picture of a region ([`compose`] for `[screenshot] hdr`): a new FP16 texture of the
/// grid's size in `state`, the HDR state of the screen the region is anchored at. The picture of
/// an output in HDR mode is in that encoding already and is drawn as it is; the still of one in
/// SDR mode is sRGB and is converted as that screen shows SDR content.
pub(crate) fn compose_hdr(
    renderer: &mut VulkanRenderer,
    grid: &ExportGrid,
    outputs: &[GridOutput],
    parts: &[Part<'_>],
    state: OutputColorState,
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    compose_in(renderer, grid, outputs, parts, state, Fourcc::Abgr16161616f)
}

/// Draws `parts` onto `grid` in `state`, into a new texture of `fourcc`, over opaque black. The
/// renderer's colour state is put back afterwards.
fn compose_in(
    renderer: &mut VulkanRenderer,
    grid: &ExportGrid,
    outputs: &[GridOutput],
    parts: &[Part<'_>],
    state: OutputColorState,
    fourcc: Fourcc,
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    let context = renderer.context_id();
    let elements: Vec<SkarnRenderElement> = parts
        .iter()
        .map(|(index, texture, description)| {
            let size = texture.size();
            let rect = grid.placement(outputs, *index, (size.w, size.h).into());
            let element = PhysicalTexture::new(Id::new(), context.clone(), (*texture).clone(), rect, true);
            SkarnRenderElement::Physical(ColorManaged::new(element, *description, &state))
        })
        .collect();
    let display = renderer.output_color();
    renderer.set_output_color(state);
    let result = draw(renderer, grid.size, &elements, Color32F::BLACK, fourcc);
    renderer.set_output_color(display);
    result
}

/// Draws `elements` (front to back) whole over `clear` into a new texture of `fourcc` and `size`,
/// at scale 1, in the renderer's current colour state.
pub(crate) fn draw(
    renderer: &mut VulkanRenderer,
    size: Size<i32, Physical>,
    elements: &[SkarnRenderElement],
    clear: Color32F,
    fourcc: Fourcc,
) -> Result<(VulkanTexture, SyncPoint), VulkanError> {
    let mut texture = renderer.create_buffer(fourcc, (size.w, size.h).into())?;
    let sync = {
        let mut target = renderer.bind(&mut texture)?;
        let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
        match tracker.render_output(renderer, &mut target, 0, elements, clear) {
            Ok(result) => result.sync,
            Err(DamageError::Rendering(err)) => return Err(err),
            Err(DamageError::OutputNoMode(_)) => return Err(VulkanError::Other("a tracker without a mode".into())),
        }
    };
    Ok((texture, sync))
}

/// The largest strip read back at once, in bytes (SH-18).
pub const STRIP_BYTES: usize = 8 << 20;

/// How many rows of `width` pixels of `pixel` bytes a strip holds: as many as fit
/// [`STRIP_BYTES`], at least one.
pub fn strip_rows(width: u32, pixel: usize) -> u32 {
    let row = (width as usize * pixel).max(1);
    (STRIP_BYTES / row).clamp(1, u32::MAX as usize) as u32
}

/// A strip's index and the fence to watch for it (`None`: its copy is done already).
pub(crate) type StripFence = (usize, Option<OwnedFd>);

/// A strip being read back.
#[derive(Debug)]
struct Strip {
    /// The rows of the image it fills.
    rows: Range<u32>,
    mapping: VulkanTextureMapping,
}

/// A region of a texture coming back to the CPU in strips (03 §4.5).
#[derive(Debug)]
pub(crate) struct Readback {
    /// Kept until every strip is copied.
    _texture: VulkanTexture,
    /// Premultiplied RGBA, rows packed, filled strip by strip: bytes ([`Readback::start`]) or
    /// half floats ([`Readback::start_hdr`]).
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    opaque: bool,
    /// Bytes per pixel: 4 or [`HdrImage::PIXEL`].
    pixel: usize,
    /// The strips still out, by index.
    strips: Vec<Option<Strip>>,
}

impl Readback {
    /// Submits the copies of `region` of `texture` (an `Abgr8888` texture: R, G, B, A in memory,
    /// tiny-skia's layout) in strips. Returns the readback and each strip's index with the fence
    /// to watch for it (`None`: done already). `opaque` is what the image says of its alpha.
    pub fn start(
        renderer: &mut VulkanRenderer,
        texture: VulkanTexture,
        region: Rectangle<i32, Buffer>,
        opaque: bool,
    ) -> Result<(Readback, Vec<StripFence>), VulkanError> {
        Self::start_as(renderer, texture, region, opaque, Fourcc::Abgr8888, 4)
    }

    /// [`Readback::start`] for an HDR picture (an `Abgr16161616f` texture: four half floats a
    /// pixel), which [`Readback::into_hdr`] gives.
    pub fn start_hdr(
        renderer: &mut VulkanRenderer,
        texture: VulkanTexture,
        region: Rectangle<i32, Buffer>,
        opaque: bool,
    ) -> Result<(Readback, Vec<StripFence>), VulkanError> {
        Self::start_as(renderer, texture, region, opaque, Fourcc::Abgr16161616f, HdrImage::PIXEL)
    }

    fn start_as(
        renderer: &mut VulkanRenderer,
        texture: VulkanTexture,
        region: Rectangle<i32, Buffer>,
        opaque: bool,
        fourcc: Fourcc,
        pixel: usize,
    ) -> Result<(Readback, Vec<StripFence>), VulkanError> {
        let (width, height) = (region.size.w as u32, region.size.h as u32);
        let per_strip = strip_rows(width, pixel);
        let mut strips = Vec::new();
        let mut fences = Vec::new();
        let mut first = 0;
        while first < height {
            let last = (first + per_strip).min(height);
            let rect = Rectangle::new(
                (region.loc.x, region.loc.y + first as i32).into(),
                (region.size.w, (last - first) as i32).into(),
            );
            let PendingReadback { mapping, fence } = renderer.copy_texture_async(&texture, rect, fourcc)?;
            fences.push((strips.len(), fence));
            strips.push(Some(Strip {
                rows: first..last,
                mapping,
            }));
            first = last;
        }
        let readback = Readback {
            _texture: texture,
            pixels: vec![0; width as usize * height as usize * pixel],
            width,
            height,
            opaque,
            pixel,
            strips,
        };
        Ok((readback, fences))
    }

    /// Strip `index`'s fence is readable: its rows are copied into the image (mapping does not
    /// wait then). Returns whether every strip is in.
    pub fn strip_ready(&mut self, renderer: &mut VulkanRenderer, index: usize) -> Result<bool, VulkanError> {
        if let Some(strip) = self.strips.get_mut(index).and_then(Option::take) {
            let bytes = renderer.map_texture(&strip.mapping)?;
            let stride = self.width as usize * self.pixel;
            let start = strip.rows.start as usize * stride;
            let end = strip.rows.end as usize * stride;
            let len = end - start;
            if bytes.len() < len {
                return Err(VulkanError::Other(format!(
                    "a readback strip holds {} bytes, not {len}",
                    bytes.len()
                )));
            }
            self.pixels[start..end].copy_from_slice(&bytes[..len]);
        }
        Ok(self.is_complete())
    }

    /// Whether every strip is in.
    pub fn is_complete(&self) -> bool {
        self.strips.iter().all(Option::is_none)
    }

    /// The image, once complete.
    pub fn into_image(self) -> RgbaImage {
        RgbaImage {
            width: self.width,
            height: self.height,
            pixels: self.pixels,
            opaque: self.opaque,
        }
    }

    /// The HDR picture of a readback started with [`Readback::start_hdr`], once complete. `sdr`
    /// is how sRGB becomes its encoding ([`HdrImage::sdr`]).
    pub fn into_hdr(self, sdr: Conversion) -> HdrImage {
        HdrImage {
            width: self.width,
            height: self.height,
            pixels: self.pixels,
            opaque: self.opaque,
            sdr,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(x: i32, y: i32, w: i32, h: i32, scale: f64) -> GridOutput {
        GridOutput {
            area: Rectangle::new((x, y).into(), (w, h).into()),
            scale,
        }
    }

    fn region(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The user's DP-1: 3840 × 2160 at 1.5.
    fn dp1() -> GridOutput {
        output(0, 0, 2560, 1440, 1.5)
    }

    #[test]
    fn a_region_on_one_output_is_its_pixels() {
        let grid = export_grid(region(100.0, 100.0, 801.0, 601.0), &[dp1()], 16384).unwrap();
        assert_eq!(
            grid,
            ExportGrid {
                scale: 1.5,
                anchor: 0,
                left: 150,
                top: 150,
                // 1351.5 rounds to 1352, 1051.5 to 1052.
                size: (1202, 902).into(),
                lowered: false,
            }
        );
        let snapped = grid.region(&[dp1()]);
        assert_eq!(snapped.loc, (100.0, 100.0).into());
        assert!((snapped.size.w - 801.333_333).abs() < 1e-5);
        assert!((snapped.size.h - 601.333_333).abs() < 1e-5);
    }

    #[test]
    fn two_outputs_of_different_scales() {
        let outputs = [dp1(), output(2560, 0, 1920, 1080, 1.0)];
        let grid = export_grid(region(2400.0, 200.0, 400.0, 300.0), &outputs, 16384).unwrap();
        assert_eq!(grid.scale, 1.5);
        assert_eq!(grid.anchor, 0, "the only output at 1.5");
        assert_eq!((grid.left, grid.top), (3600, 300));
        assert_eq!(grid.size, (600, 450).into());
        // DP-1's still lands 1:1; HDMI's 1920 px are drawn 2880 px wide at x = 240.
        let dp1_still = grid.placement(&outputs, 0, (3840, 2160).into());
        assert_eq!(dp1_still, Rectangle::new((-3600, -300).into(), (3840, 2160).into()));
        let hdmi = grid.placement(&outputs, 1, (1920, 1080).into());
        assert_eq!(hdmi, Rectangle::new((240, -300).into(), (2880, 1620).into()));
    }

    #[test]
    fn the_anchor_holds_most_of_the_region_and_ties_go_first() {
        let outputs = [output(0, 0, 1000, 1000, 2.0), output(1000, 0, 1000, 1000, 2.0)];
        let grid = export_grid(region(900.0, 0.0, 300.0, 10.0), &outputs, 16384).unwrap();
        assert_eq!(grid.anchor, 1, "200 of the 300 pixels are on the second");
        let grid = export_grid(region(900.0, 0.0, 200.0, 10.0), &outputs, 16384).unwrap();
        assert_eq!(grid.anchor, 0, "a tie goes to the first in space order");
        // A lower scale holding more of the region does not anchor.
        let outputs = [output(0, 0, 1000, 1000, 1.0), output(1000, 0, 1000, 1000, 1.25)];
        let grid = export_grid(region(100.0, 0.0, 1000.0, 10.0), &outputs, 16384).unwrap();
        assert_eq!((grid.anchor, grid.scale), (1, 1.25));
    }

    #[test]
    fn a_region_too_long_for_the_renderer_is_lowered() {
        let outputs = [output(0, 0, 10000, 1000, 2.0)];
        let grid = export_grid(region(0.0, 0.0, 10000.0, 1000.0), &outputs, 16384).unwrap();
        assert!(grid.lowered);
        assert!((grid.scale - 1.6384).abs() < 1e-12);
        assert_eq!(grid.size, (16384, 1638).into());
        let fits = export_grid(region(0.0, 0.0, 8192.0, 1000.0), &outputs, 16384).unwrap();
        assert!(!fits.lowered, "exactly the limit fits");
        assert_eq!(fits.size.w, 16384);
    }

    #[test]
    fn empty_or_outside_regions_are_invalid() {
        let outputs = [dp1()];
        for bad in [
            region(10.0, 10.0, 0.0, 10.0),
            region(10.0, 10.0, 10.0, 0.5),
            region(3000.0, 0.0, 100.0, 100.0),
            // Touching the edge is no overlap.
            region(2560.0, 0.0, 100.0, 100.0),
        ] {
            assert_eq!(
                export_grid(bad, &outputs, 16384),
                Err(ErrorCode::InvalidRegion),
                "{bad:?}"
            );
        }
        assert_eq!(
            export_grid(region(0.0, 0.0, 10.0, 10.0), &[], 16384),
            Err(ErrorCode::InvalidRegion)
        );
    }

    #[test]
    fn half_pixels_round_away_from_zero() {
        let outputs = [output(-100, 0, 1000, 1000, 1.5)];
        let grid = export_grid(region(1.0, 1.0, 3.0, 3.0), &outputs, 16384).unwrap();
        // 101 × 1.5 = 151.5 → 152, 104 × 1.5 = 156; 1.5 → 2, 6.
        assert_eq!((grid.left, grid.top), (152, 2));
        assert_eq!(grid.size, (4, 4).into());
        // Left of the anchor: −1 × 1.5 = −1.5 → −2, away from zero; 2 × 1.5 = 3.
        let outputs = [output(-100, 0, 99, 1000, 1.0), output(0, 0, 1000, 1000, 1.5)];
        let grid = export_grid(region(-1.0, 0.0, 3.0, 3.0), &outputs, 16384).unwrap();
        assert_eq!((grid.anchor, grid.left, grid.size.w), (1, -2, 5));
    }

    #[test]
    fn rotated_outputs_and_negative_coordinates() {
        // A portrait output (its logical sides swapped) left of the origin.
        let outputs = [output(-1080, -500, 1080, 1920, 1.0), output(0, 0, 2560, 1440, 1.5)];
        let grid = export_grid(region(-1000.0, -400.0, 500.0, 1000.0), &outputs, 16384).unwrap();
        assert_eq!(grid.anchor, 0);
        assert_eq!((grid.left, grid.top), (80, 100));
        assert_eq!(grid.size, (500, 1000).into());
        // A region over both anchors at the larger scale.
        let grid = export_grid(region(-100.0, 0.0, 200.0, 100.0), &outputs, 16384).unwrap();
        assert_eq!((grid.anchor, grid.scale), (1, 1.5));
        assert_eq!((grid.left, grid.top, grid.size), (-150, 0, (300, 150).into()));
        let portrait = grid.placement(&outputs, 0, (1080, 1920).into());
        assert_eq!(portrait, Rectangle::new((-1470, -750).into(), (1620, 2880).into()));
    }

    #[test]
    fn snapping_is_idempotent() {
        let outputs = [dp1(), output(2560, 0, 1920, 1080, 1.0)];
        for rect in [
            region(100.3, 100.7, 801.1, 600.2),
            region(2400.4, 200.2, 400.9, 300.3),
            region(0.2, 0.2, 4479.0, 1079.0),
        ] {
            let once = snap_region(rect, &outputs, 16384).unwrap();
            let twice = snap_region(once, &outputs, 16384).unwrap();
            assert!((once.loc.x - twice.loc.x).abs() < 1e-9, "{rect:?}");
            assert!((once.loc.y - twice.loc.y).abs() < 1e-9, "{rect:?}");
            assert!((once.size.w - twice.size.w).abs() < 1e-9, "{rect:?}");
            assert!((once.size.h - twice.size.h).abs() < 1e-9, "{rect:?}");
        }
        assert_eq!(snap_region(region(9000.0, 0.0, 5.0, 5.0), &outputs, 16384), None);
    }

    #[test]
    fn strips_hold_at_most_eight_mebibytes() {
        assert_eq!(strip_rows(3840, 4), 546);
        assert!(strip_rows(3840, 4) as usize * 3840 * 4 <= STRIP_BYTES);
        assert_eq!(strip_rows(1 << 22, 4), 1, "a row longer than a strip is a strip");
        assert_eq!(strip_rows(1, 4), (STRIP_BYTES / 4) as u32);
        // An HDR picture's pixels are twice as large: half as many rows.
        assert_eq!(strip_rows(3840, HdrImage::PIXEL), 273);
        assert!(strip_rows(3840, HdrImage::PIXEL) as usize * 3840 * HdrImage::PIXEL <= STRIP_BYTES);
    }
}
