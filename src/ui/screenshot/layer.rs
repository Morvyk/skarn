//! The live annotation layer of one output (03 §7.8): what the annotations look like there,
//! drawn on the CPU with the same rasteriser the export uses ([`annotate::rasterise`]), at the
//! output's native resolution, and uploaded into a texture where they changed.
//!
//! Model changes only mark rectangles dirty. Nothing is rasterised until the output is drawn,
//! and then once for everything that changed since, however many motion events came: a pen
//! segment redraws the few pixels around it, not the output. The texture is shown as a
//! [`PhysicalTexture`] whose damage is exactly what was uploaded, so the output's damage
//! tracker redraws no more either.

use resvg::tiny_skia::{Pixmap, PixmapMut};
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{element::Id, utils::DamageBag, ImportMem, Renderer},
    },
    utils::{Buffer, Physical, Rectangle, Size},
};
use tracing::warn;

use crate::{
    backend::render_elements::PhysicalTexture,
    render::{VulkanRenderer, VulkanTexture},
    screenshot::annotate::{self, Annotation, FontSpecTemplate, TextRaster, ToPixels},
};

/// How many changes of the texture a damage tracker can catch up with before it redraws the
/// layer whole.
const DAMAGE_HISTORY: usize = 16;

/// One output's annotations as pixels (see the module documentation).
pub struct AnnotationLayer {
    /// The output's still size, premultiplied RGBA8 (R, G, B, A in memory).
    pixmap: Pixmap,
    /// `pixmap` on the GPU, `Abgr8888` (the same byte order); made at the first draw.
    texture: Option<VulkanTexture>,
    /// The texture's changes, for the element's damage.
    damage: DamageBag<i32, Buffer>,
    /// The element's id, stable while the editor is up.
    id: Id,
    /// What to rasterise again before the next draw, in the layer's pixels.
    dirty: Option<Rectangle<i32, Physical>>,
}

impl std::fmt::Debug for AnnotationLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnnotationLayer")
            .field("size", &(self.pixmap.width(), self.pixmap.height()))
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

impl AnnotationLayer {
    /// An empty layer of `size` pixels; `None` for an empty size.
    pub fn new(size: Size<i32, Physical>) -> Option<AnnotationLayer> {
        let pixmap = Pixmap::new(u32::try_from(size.w).ok()?, u32::try_from(size.h).ok()?)?;
        Some(AnnotationLayer {
            pixmap,
            texture: None,
            damage: DamageBag::new(DAMAGE_HISTORY),
            id: Id::new(),
            dirty: None,
        })
    }

    /// The layer's size in pixels.
    pub fn size(&self) -> Size<i32, Physical> {
        (self.pixmap.width() as i32, self.pixmap.height() as i32).into()
    }

    /// `rect` (the layer's pixels) is to be drawn again.
    pub fn invalidate(&mut self, rect: Rectangle<i32, Physical>) {
        let Some(rect) = rect.intersection(Rectangle::from_size(self.size())) else {
            return;
        };
        if rect.is_empty() {
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(dirty) => dirty.merge(rect),
            None => rect,
        });
    }

    /// Whether something is to be drawn again.
    #[cfg(test)]
    pub fn is_dirty(&self) -> bool {
        self.dirty.is_some()
    }

    /// Draws the dirty rectangle again from `items` (and `extra`, the shape being drawn or the
    /// text box being edited), mapped into the layer's pixels by `map`, and uploads it. Returns
    /// the element that shows the layer, `None` when the texture cannot be made.
    #[allow(clippy::too_many_arguments)]
    pub fn element(
        &mut self,
        renderer: &mut VulkanRenderer,
        items: &[Annotation],
        extra: Option<&Annotation>,
        map: ToPixels,
        fonts: &mut dyn TextRaster,
        font: &FontSpecTemplate,
    ) -> Option<PhysicalTexture> {
        let dirty = self.redraw(items, extra, map, fonts, font);
        let size = self.size();
        let region = |rect: Rectangle<i32, Physical>| {
            Rectangle::<i32, Buffer>::new((rect.loc.x, rect.loc.y).into(), (rect.size.w, rect.size.h).into())
        };
        match &self.texture {
            None => {
                let texture = renderer
                    .import_memory(self.pixmap.data(), Fourcc::Abgr8888, (size.w, size.h).into(), false)
                    .map_err(|err| warn!("cannot upload the annotations: {err}"))
                    .ok()?;
                self.texture = Some(texture);
                self.damage.add([Rectangle::from_size((size.w, size.h).into())]);
            }
            Some(texture) => {
                if let Some(dirty) = dirty {
                    if let Err(err) = renderer.update_memory(texture, self.pixmap.data(), region(dirty)) {
                        warn!("cannot upload the annotations: {err}");
                        // Try the whole of it again next time.
                        self.dirty = Some(Rectangle::from_size(size));
                        return None;
                    }
                    self.damage.add([region(dirty)]);
                }
            }
        }
        let texture = self.texture.clone()?;
        let element = PhysicalTexture::new(
            self.id.clone(),
            renderer.context_id(),
            texture,
            Rectangle::from_size(size),
            false,
        );
        Some(element.with_damage(self.damage.snapshot()))
    }

    /// Rasterises the dirty rectangle into the pixmap: every annotation that meets it, drawn
    /// into a scratch pixmap of that size, then copied in over what was there. Returns what was
    /// redrawn.
    fn redraw(
        &mut self,
        items: &[Annotation],
        extra: Option<&Annotation>,
        map: ToPixels,
        fonts: &mut dyn TextRaster,
        font: &FontSpecTemplate,
    ) -> Option<Rectangle<i32, Physical>> {
        let dirty = self.dirty.take()?;
        let (w, h) = (dirty.size.w as u32, dirty.size.h as u32);
        let mut scratch = Pixmap::new(w, h)?;
        let offset = (dirty.loc.x, dirty.loc.y);
        for annotation in items.iter().chain(extra) {
            if !map.rect(annotation.bounds()).overlaps(dirty) {
                continue;
            }
            let mut target = scratch.as_mut();
            annotate::rasterise(std::slice::from_ref(annotation), map, offset, &mut target, fonts, font);
        }
        copy_into(&mut self.pixmap.as_mut(), &scratch, dirty);
        Some(dirty)
    }

    /// The premultiplied RGBA of pixel (`x`, `y`) (tests).
    #[cfg(test)]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * self.pixmap.width() + x) * 4) as usize;
        self.pixmap.data()[index..index + 4].try_into().unwrap()
    }

    /// Draws the dirty rectangle without uploading it (tests).
    #[cfg(test)]
    pub fn redraw_for_test(
        &mut self,
        items: &[Annotation],
        extra: Option<&Annotation>,
        map: ToPixels,
    ) -> Option<Rectangle<i32, Physical>> {
        self.redraw(items, extra, map, &mut annotate::NoText, &FontSpecTemplate::default())
    }
}

/// Copies `scratch` into `target` at `rect` (the scratch's size), replacing what was there.
fn copy_into(target: &mut PixmapMut<'_>, scratch: &Pixmap, rect: Rectangle<i32, Physical>) {
    let stride = target.width() as usize * 4;
    let row = rect.size.w as usize * 4;
    let data = target.data_mut();
    for (y, source) in scratch.data().chunks_exact(row).enumerate() {
        let start = (rect.loc.y as usize + y) * stride + rect.loc.x as usize * 4;
        data[start..start + row].copy_from_slice(source);
    }
}

#[cfg(test)]
mod tests {
    use smithay::utils::Point;

    use super::*;
    use crate::{decor::Rgba, screenshot::annotate::Shape};

    fn line(from: (f64, f64), to: (f64, f64)) -> Annotation {
        Annotation {
            shape: Shape::Pen(vec![Point::from(from), Point::from(to)]),
            color: Rgba::rgb(0xda, 0x44, 0x53),
            width: 4.0,
        }
    }

    #[test]
    fn only_what_changed_is_drawn_again() {
        let mut layer = AnnotationLayer::new((200, 100).into()).unwrap();
        let map = ToPixels {
            origin: Point::from((1000.0, 0.0)),
            scale: 1.5,
        };
        assert_eq!(
            layer.redraw_for_test(&[], None, map),
            None,
            "nothing dirty, nothing drawn"
        );
        let stroke = line((1010.0, 20.0), (1040.0, 20.0));
        layer.invalidate(map.rect(stroke.bounds()));
        let drawn = layer.redraw_for_test(std::slice::from_ref(&stroke), None, map).unwrap();
        assert!(drawn.size.w < 60 && drawn.size.h < 20, "{drawn:?}");
        // The stroke is there, in the layer's pixels: (1020 − 1000) × 1.5 = 30.
        assert_eq!(layer.pixel(30, 30), [0xda, 0x44, 0x53, 0xff]);
        assert_eq!(layer.pixel(150, 80), [0; 4]);
        // Undone: its rectangle is drawn again without it.
        layer.invalidate(map.rect(stroke.bounds()));
        layer.redraw_for_test(&[], None, map);
        assert_eq!(layer.pixel(30, 30), [0; 4]);
        // Off the layer: nothing to do.
        layer.invalidate(Rectangle::new((500, 500).into(), (10, 10).into()));
        assert!(!layer.is_dirty());
    }
}
