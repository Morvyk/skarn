//! Frames for an output of a GPU other than the one Skarn composes on.
//!
//! Skarn composes on one GPU, the primary one: every client buffer is imported there and every
//! texture of its own lives there. A connector of another GPU (the external ports of a laptop
//! with two, a second card) is driven by that GPU's KMS device, whose framebuffers only its own
//! renderer draws into. So an output there gets its frames in two steps
//! ([`super::sink::OutputSink::Remote`]): the list is composed on the primary GPU into a
//! picture of the whole screen, upright, in the output's own encoding and in its framebuffer's
//! format (the [`Transfer`]), and the output's GPU draws that picture as it is into its next
//! buffer: one element that covers the screen, with the picture's damage. What the output
//! shows is, to the bit, what the primary GPU composed; the brightness, the night light, the
//! zoom and the blending are in the picture already, as they are in any frame, and so is the
//! pointer: nothing of such an output is on a plane of its own.
//!
//! The picture crosses in one of two ways ([`Crossing`]): in a dma-buf both GPUs can use, which
//! the primary renders into and the other samples, or, where the two share no layout of the
//! format (or `SKARN_GPU_COPY` says so), through memory: read back from the primary GPU and
//! uploaded to the other, the damaged part only.
//!
//! Either way the primary GPU's render is waited for on the CPU before the other GPU draws:
//! two devices share no queue to order the two on.

use smithay::{
    backend::{
        allocator::{
            dmabuf::{AsDmabuf, Dmabuf},
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Allocator, Fourcc, Modifier,
        },
        drm::DrmDeviceFd,
        renderer::{
            damage::{Error as DamageError, OutputDamageTracker},
            element::{Id, RenderElementStates},
            utils::DamageBag,
            Bind, Color32F, ExportMem, ImportDma, ImportMem, Offscreen, Renderer,
        },
    },
    output::Output,
    utils::{Buffer, Physical, Rectangle, Scale, Size, Transform},
};
use tracing::{info, warn};

use super::{
    render_elements::{ColorManaged, PhysicalTexture, SkarnRenderElement},
    surface::{renderer_failure, RenderFailure},
};
use crate::render::{VulkanRenderer, VulkanTexture};

/// How a picture gets from the GPU it is composed on to the one that shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Crossing {
    /// In a dma-buf both GPUs have.
    DmaBuf,
    /// Through memory: read back from one, uploaded to the other.
    Memory,
}

impl Crossing {
    /// For the log.
    pub fn name(self) -> &'static str {
        match self {
            Crossing::DmaBuf => "dma-buf",
            Crossing::Memory => "memory",
        }
    }
}

/// The two ends of a crossing.
enum Link {
    /// One buffer: the composing GPU's render target, the other GPU's texture (which its
    /// renderer keeps by the buffer).
    Shared { buffer: Dmabuf },
    /// The composing GPU's target, the picture in memory (whole: an upload names a part of the
    /// whole image), and the other GPU's texture once something was uploaded.
    Copied {
        staging: VulkanTexture,
        pixels: Vec<u8>,
        texture: Option<VulkanTexture>,
    },
}

/// The picture of an output for the GPU that shows it (see the module documentation).
pub(super) struct Transfer {
    /// The output's size in pixels, upright.
    size: Size<i32, Physical>,
    /// The scale its elements are built at.
    scale: f64,
    /// The picture's format: the framebuffer's, with alpha where that has none.
    format: Fourcc,
    link: Link,
    tracker: OutputDamageTracker,
    /// The damage of its updates, which the element that shows it carries.
    damage: DamageBag<i32, Buffer>,
    id: Id,
    /// Whether it holds a frame.
    drawn: bool,
    /// The pictures that crossed.
    crossed: u64,
    /// The pixels that crossed: the damage of each picture (its bounding box through memory).
    crossed_pixels: u64,
}

/// The format a picture of a framebuffer in `format` is drawn in: the same bytes, with an alpha
/// channel nothing reads where the framebuffer has padding (the renderer draws offscreen only
/// into formats with alpha).
pub(super) fn with_alpha(format: Fourcc) -> Fourcc {
    match format {
        Fourcc::Xrgb8888 => Fourcc::Argb8888,
        Fourcc::Xbgr8888 => Fourcc::Abgr8888,
        Fourcc::Xrgb2101010 => Fourcc::Argb2101010,
        Fourcc::Xbgr2101010 => Fourcc::Abgr2101010,
        Fourcc::Xbgr16161616f => Fourcc::Abgr16161616f,
        other => other,
    }
}

/// The bytes of a pixel of a picture in `format` (one [`with_alpha`] returns).
fn bytes_per_pixel(format: Fourcc) -> usize {
    match format {
        Fourcc::Abgr16161616f | Fourcc::Xbgr16161616f => 8,
        _ => 4,
    }
}

/// The rectangle that holds every one of `rects`, inside a picture of `size`; `None` for none.
pub(super) fn bounds(rects: &[Rectangle<i32, Physical>], size: Size<i32, Physical>) -> Option<Rectangle<i32, Buffer>> {
    let whole = Rectangle::from_size(size);
    let mut all: Option<Rectangle<i32, Physical>> = None;
    for rect in rects.iter().filter_map(|rect| rect.intersection(whole)) {
        if rect.size.w <= 0 || rect.size.h <= 0 {
            continue;
        }
        all = Some(match all {
            Some(all) => all.merge(rect),
            None => rect,
        });
    }
    all.map(|all| Rectangle::new((all.loc.x, all.loc.y).into(), (all.size.w, all.size.h).into()))
}

/// Writes the rows of `region` (tight in `part`) into `pixels`, the whole picture `width` pixels
/// wide.
pub(super) fn store(pixels: &mut [u8], width: usize, bpp: usize, region: Rectangle<i32, Buffer>, part: &[u8]) {
    let (x, y) = (region.loc.x as usize, region.loc.y as usize);
    let (w, h) = (region.size.w as usize, region.size.h as usize);
    let row = w * bpp;
    for line in 0..h {
        let from = line * row;
        let to = ((y + line) * width + x) * bpp;
        pixels[to..to + row].copy_from_slice(&part[from..from + row]);
    }
}

impl Link {
    /// A buffer of `size` in `format` in a layout the one GPU renders into and the other
    /// samples, taken by both.
    fn shared(
        composer: &mut VulkanRenderer,
        presenter: &mut VulkanRenderer,
        gbm: &GbmDevice<DrmDeviceFd>,
        format: Fourcc,
        size: Size<i32, Physical>,
    ) -> Result<Link, String> {
        let renders = composer.render_formats();
        let samples = presenter.dmabuf_formats();
        let modifiers: Vec<Modifier> = renders
            .iter()
            .filter(|render| {
                render.code == format
                    && render.modifier != Modifier::Invalid
                    && samples
                        .iter()
                        .any(|sample| sample.code == format && sample.modifier == render.modifier)
            })
            .map(|render| render.modifier)
            .collect();
        if modifiers.is_empty() {
            return Err(format!("the two GPUs share no layout of {format:?}"));
        }
        let mut allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING);
        let buffer = allocator
            .create_buffer(size.w as u32, size.h as u32, format, &modifiers)
            .map_err(|err| format!("no buffer: {err}"))?;
        let mut buffer = buffer.export().map_err(|err| format!("no dma-buf of the buffer: {err}"))?;
        composer
            .bind(&mut buffer)
            .map(drop)
            .map_err(|err| format!("the composing GPU cannot draw into it: {err}"))?;
        presenter
            .import_dmabuf(&buffer, None)
            .map_err(|err| format!("the output's GPU cannot sample it: {err}"))?;
        Ok(Link::Shared { buffer })
    }

    /// A target on the composing GPU to read back and upload to the other.
    fn copied(
        composer: &mut VulkanRenderer,
        presenter: &mut VulkanRenderer,
        format: Fourcc,
        size: Size<i32, Physical>,
    ) -> Result<Link, String> {
        if !composer.offscreen_formats().contains(&format) {
            return Err(format!("the composing GPU cannot draw {format:?} offscreen"));
        }
        if !presenter.mem_formats().any(|known| known == format) {
            return Err(format!("the output's GPU takes no {format:?} from memory"));
        }
        let staging = composer
            .create_buffer(format, (size.w, size.h).into())
            .map_err(|err| format!("no target on the composing GPU: {err}"))?;
        let bytes = size.w as usize * size.h as usize * bytes_per_pixel(format);
        Ok(Link::Copied {
            staging,
            pixels: vec![0; bytes],
            texture: None,
        })
    }

    fn crossing(&self) -> Crossing {
        match self {
            Link::Shared { .. } => Crossing::DmaBuf,
            Link::Copied { .. } => Crossing::Memory,
        }
    }
}

impl Transfer {
    /// A picture of `size` at `scale` in `format`, crossing in a dma-buf where the GPUs have
    /// one in common (and `copy` does not forbid it), else through memory.
    #[allow(clippy::too_many_arguments)]
    fn new(
        composer: &mut VulkanRenderer,
        presenter: &mut VulkanRenderer,
        gbm: Option<&GbmDevice<DrmDeviceFd>>,
        copy: bool,
        output: &Output,
        size: Size<i32, Physical>,
        scale: f64,
        format: Fourcc,
    ) -> Result<Transfer, RenderFailure> {
        let shared = match gbm {
            _ if copy => Err("SKARN_GPU_COPY".to_owned()),
            Some(gbm) => Link::shared(composer, presenter, gbm, format, size),
            None => Err("no buffer allocator on the composing GPU".to_owned()),
        };
        let link = match shared {
            Ok(link) => link,
            Err(why) => {
                let link = Link::copied(composer, presenter, format, size).map_err(|err| {
                    RenderFailure::Other(format!(
                        "the frames of {} cannot reach its GPU: no dma-buf ({why}) and not through memory ({err})",
                        output.name()
                    ))
                })?;
                info!(
                    output = output.name(),
                    "frames reach the output's GPU through memory, which costs a copy of what changed: no dma-buf ({why})"
                );
                link
            }
        };
        info!(
            output = output.name(),
            ?size,
            ?format,
            by = link.crossing().name(),
            from = composer.device_name(),
            to = presenter.device_name(),
            "the output is of another GPU than the one Skarn composes on: its frames cross"
        );
        Ok(Transfer {
            size,
            scale,
            format,
            link,
            tracker: OutputDamageTracker::new(size, Scale::from(scale), Transform::Normal),
            damage: DamageBag::new(8),
            id: Id::new(),
            drawn: false,
            crossed: 0,
            crossed_pixels: 0,
        })
    }

    /// How its pictures cross.
    pub(super) fn crossing(&self) -> Crossing {
        self.link.crossing()
    }

    /// The pictures that crossed, and the pixels of them.
    pub(super) fn crossed(&self) -> (u64, u64) {
        (self.crossed, self.crossed_pixels)
    }

    /// Gives up what the picture holds: the next one is drawn whole.
    pub(super) fn reset(&mut self) {
        self.drawn = false;
    }
}

/// Composes `elements` on `clear` with `composer` (which is set to the output's colour state)
/// into the picture in `slot`, made when there is none for the output's size, scale and
/// `format` (its framebuffer's), brings what changed over to `presenter`'s GPU, and returns
/// the element `presenter` shows it with: the whole screen, in the output's own encoding. The
/// states are those of `elements`.
#[allow(clippy::too_many_arguments)]
pub(super) fn compose(
    slot: &mut Option<Transfer>,
    composer: &mut VulkanRenderer,
    presenter: &mut VulkanRenderer,
    gbm: Option<&GbmDevice<DrmDeviceFd>>,
    copy: bool,
    output: &Output,
    format: Fourcc,
    elements: &[SkarnRenderElement],
    clear: Color32F,
) -> Result<(SkarnRenderElement, RenderElementStates), RenderFailure> {
    let mode = output
        .current_mode()
        .ok_or_else(|| RenderFailure::Other("output has no mode".into()))?;
    let size = output.current_transform().transform_size(mode.size);
    let scale = output.current_scale().fractional_scale();
    let format = with_alpha(format);
    if !slot
        .as_ref()
        .is_some_and(|transfer| transfer.size == size && transfer.scale == scale && transfer.format == format)
    {
        // The old one first: two pictures of a 4K screen are not kept for a moment.
        *slot = None;
        *slot = Some(Transfer::new(composer, presenter, gbm, copy, output, size, scale, format)?);
    }
    let transfer = slot.as_mut().expect("the transfer was just made");
    let composing = |err| renderer_failure("composing for another GPU", &err);
    let presenting = |err| renderer_failure("bringing a frame to its GPU", &err);
    let color = composer.output_color();

    // Composed on the one GPU.
    let was_drawn = std::mem::replace(&mut transfer.drawn, false);
    let age = usize::from(was_drawn);
    let tracker = &mut transfer.tracker;
    let target = match &mut transfer.link {
        Link::Shared { buffer } => composer.bind(buffer),
        Link::Copied { staging, .. } => composer.bind(staging),
    };
    let result = target.map_err(composing).and_then(|mut target| {
        tracker
            .render_output(composer, &mut target, age, elements, clear)
            .map(|result| (result.damage.cloned(), result.sync, result.states))
            .map_err(|err| match err {
                DamageError::Rendering(err) => composing(err),
                DamageError::OutputNoMode(_) => RenderFailure::Other("the transfer's tracker has no mode".into()),
            })
    });
    let (damage, sync, states) = result?;
    transfer.drawn = was_drawn;

    // Brought over to the other.
    if let Some(damage) = damage {
        match &mut transfer.link {
            Link::Shared { .. } => {
                if sync.wait().is_err() {
                    warn!(output = output.name(), "interrupted while waiting for a frame composed for another GPU");
                }
                transfer.crossed_pixels += damage
                    .iter()
                    .map(|rect| u64::try_from(rect.size.w).unwrap_or(0) * u64::try_from(rect.size.h).unwrap_or(0))
                    .sum::<u64>();
            }
            Link::Copied {
                staging,
                pixels,
                texture,
            } => {
                if let Some(region) = bounds(&damage, size) {
                    // The copy is ordered after the render, and mapping it waits for both.
                    let mapping = composer.copy_texture(staging, region, format).map_err(composing)?;
                    let part = composer.map_texture(&mapping).map_err(composing)?;
                    store(pixels, size.w as usize, bytes_per_pixel(format), region, part);
                    drop(mapping);
                    match texture {
                        Some(texture) => presenter.update_memory(texture, pixels, region).map_err(presenting)?,
                        None => {
                            *texture = Some(
                                presenter
                                    .import_memory(pixels, format, (size.w, size.h).into(), false)
                                    .map_err(presenting)?,
                            );
                        }
                    }
                    transfer.crossed_pixels +=
                        u64::try_from(region.size.w).unwrap_or(0) * u64::try_from(region.size.h).unwrap_or(0);
                }
            }
        }
        transfer.damage.add(
            damage
                .iter()
                .map(|rect| Rectangle::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())),
        );
        transfer.drawn = true;
        transfer.crossed += 1;
    }

    // Shown by the other: the picture as it is, tagged with the encoding it was composed in.
    let texture = match &transfer.link {
        Link::Shared { buffer } => presenter.import_dmabuf(buffer, None).map_err(presenting)?,
        Link::Copied { texture, .. } => texture
            .clone()
            .ok_or_else(|| RenderFailure::Other("a frame for another GPU has no picture yet".into()))?,
    };
    let picture = PhysicalTexture::new(
        transfer.id.clone(),
        presenter.context_id(),
        texture,
        Rectangle::from_size(size),
        true,
    )
    .with_damage(transfer.damage.snapshot());
    Ok((
        SkarnRenderElement::Physical(ColorManaged::new(picture, color.description, &color)),
        states,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_picture_has_the_framebuffer_s_bytes_and_an_alpha_channel() {
        for (framebuffer, picture) in [
            (Fourcc::Xrgb8888, Fourcc::Argb8888),
            (Fourcc::Argb8888, Fourcc::Argb8888),
            (Fourcc::Xbgr8888, Fourcc::Abgr8888),
            (Fourcc::Xrgb2101010, Fourcc::Argb2101010),
            (Fourcc::Abgr2101010, Fourcc::Abgr2101010),
            (Fourcc::Xbgr2101010, Fourcc::Abgr2101010),
            (Fourcc::Xbgr16161616f, Fourcc::Abgr16161616f),
            (Fourcc::Abgr16161616f, Fourcc::Abgr16161616f),
        ] {
            assert_eq!(with_alpha(framebuffer), picture, "{framebuffer:?}");
            assert_eq!(with_alpha(picture), picture, "{picture:?} has alpha");
        }
        assert_eq!(bytes_per_pixel(Fourcc::Argb8888), 4);
        assert_eq!(bytes_per_pixel(Fourcc::Abgr2101010), 4);
        assert_eq!(bytes_per_pixel(Fourcc::Abgr16161616f), 8);
    }

    #[test]
    fn what_crosses_through_memory_is_the_box_around_the_damage() {
        let size: Size<i32, Physical> = (100, 50).into();
        assert_eq!(bounds(&[], size), None);
        assert_eq!(bounds(&[rect(10, 5, 20, 10)], size), Some(Rectangle::new((10, 5).into(), (20, 10).into())));
        // Two rectangles: the box around both.
        assert_eq!(
            bounds(&[rect(10, 5, 20, 10), rect(60, 30, 10, 10)], size),
            Some(Rectangle::new((10, 5).into(), (60, 35).into()))
        );
        // Cut to the picture; what is outside of it is nothing.
        assert_eq!(bounds(&[rect(90, 40, 50, 50)], size), Some(Rectangle::new((90, 40).into(), (10, 10).into())));
        assert_eq!(bounds(&[rect(-10, -10, 20, 20)], size), Some(Rectangle::new((0, 0).into(), (10, 10).into())));
        assert_eq!(bounds(&[rect(200, 200, 5, 5)], size), None);
        assert_eq!(bounds(&[rect(10, 10, 0, 5)], size), None);
    }

    #[test]
    fn a_part_read_back_lands_where_it_was_in_the_picture() {
        // A 4x3 picture of two-byte pixels, and the 2x2 part at (1, 1) of it.
        let mut pixels = vec![0u8; 4 * 3 * 2];
        let part = [1, 2, 3, 4, 5, 6, 7, 8];
        store(&mut pixels, 4, 2, Rectangle::new((1, 1).into(), (2, 2).into()), &part);
        #[rustfmt::skip]
        let expected = [
            0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 1, 2, 3, 4, 0, 0,
            0, 0, 5, 6, 7, 8, 0, 0,
        ];
        assert_eq!(pixels, expected);
        // What was there outside the part stays.
        store(&mut pixels, 4, 2, Rectangle::new((0, 0).into(), (1, 1).into()), &[9, 9]);
        assert_eq!(pixels[..2], [9, 9]);
        assert_eq!(pixels[10..14], [1, 2, 3, 4]);
    }
}
