//! CPU-side images used by the decorations: premultiplied `ARGB8888` pixels in memory order
//! B, G, R, A (little-endian `DRM_FORMAT_ARGB8888`, what `wl_shm` and the Xcursor files use and
//! what [`MemoryRenderBuffer`] uploads without conversion).
//!
//! Everything here runs on the CPU, so it is only used for things that change rarely (a
//! title, an icon, a button glyph) and the result is cached as a texture; the per-frame work
//! is GPU only.

use serde::{Deserialize, Serialize};
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::Transform,
};

/// A straight (non-premultiplied) 8-bit sRGB colour with alpha.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    /// Opaque colour.
    pub const fn rgb(r: u8, g: u8, b: u8) -> Rgba {
        Rgba { r, g, b, a: 255 }
    }

    /// Colour with alpha.
    #[allow(clippy::self_named_constructors)]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Rgba {
        Rgba { r, g, b, a }
    }

    /// Parses `#rgb`, `#rgba`, `#rrggbb` or `#rrggbbaa` (the `#` is optional).
    pub fn parse(text: &str) -> Result<Rgba, String> {
        let hex = text.trim().trim_start_matches('#');
        let nibble = |c: u8| -> Result<u8, String> {
            (c as char)
                .to_digit(16)
                .map(|d| d as u8)
                .ok_or_else(|| format!("{text:?} is not a hex colour (#rrggbb or #rrggbbaa)"))
        };
        let bytes = hex.as_bytes();
        let channels: Vec<u8> = match bytes.len() {
            3 | 4 => bytes
                .iter()
                .map(|&c| nibble(c).map(|d| d * 17))
                .collect::<Result<_, _>>()?,
            6 | 8 => bytes
                .chunks(2)
                .map(|pair| Ok::<u8, String>(nibble(pair[0])? * 16 + nibble(pair[1])?))
                .collect::<Result<_, _>>()?,
            _ => return Err(format!("{text:?} is not a hex colour (#rrggbb or #rrggbbaa)")),
        };
        Ok(Rgba {
            r: channels[0],
            g: channels[1],
            b: channels[2],
            a: channels.get(3).copied().unwrap_or(255),
        })
    }

    /// The colour premultiplied and packed as one `ARGB8888` pixel in memory order (B, G, R, A).
    pub fn premultiplied_bytes(self) -> [u8; 4] {
        let a = self.a as u32;
        let mul = |c: u8| ((c as u32 * a + 127) / 255) as u8;
        [mul(self.b), mul(self.g), mul(self.r), self.a]
    }

    /// The colour as premultiplied floats (what [`smithay::backend::renderer::Color32F`] holds).
    pub fn to_color32f(self) -> smithay::backend::renderer::Color32F {
        let a = self.a as f32 / 255.0;
        smithay::backend::renderer::Color32F::new(
            self.r as f32 / 255.0 * a,
            self.g as f32 / 255.0 * a,
            self.b as f32 / 255.0 * a,
            a,
        )
    }

    /// `self` with its alpha replaced.
    pub fn with_alpha(self, a: u8) -> Rgba {
        Rgba { a, ..self }
    }
}

/// Always `"#rrggbbaa"`, which [`Rgba::parse`] reads back exactly.
impl Serialize for Rgba {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Rgba { r, g, b, a } = *self;
        serializer.collect_str(&format_args!("#{r:02x}{g:02x}{b:02x}{a:02x}"))
    }
}

impl<'de> Deserialize<'de> for Rgba {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Rgba::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// A premultiplied `ARGB8888` image (memory order B, G, R, A per pixel, rows top to bottom,
/// no padding).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Image {
    /// A fully transparent image.
    pub fn new(width: u32, height: u32) -> Image {
        Image {
            width,
            height,
            pixels: vec![0; (width as usize) * (height as usize) * 4],
        }
    }

    /// `width * height * 4` bytes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn len(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }

    /// Whether the image has no pixels.
    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Byte offset of pixel (`x`, `y`).
    #[inline]
    pub fn offset(&self, x: u32, y: u32) -> usize {
        (y as usize * self.width as usize + x as usize) * 4
    }

    /// Composites a premultiplied source pixel `src` (B, G, R, A) over pixel (`x`, `y`)
    /// with an extra coverage factor `coverage` (0..=255): `dst = src * coverage + dst * (1 - a)`.
    #[inline]
    pub fn blend(&mut self, x: u32, y: u32, src: [u8; 4], coverage: u8) {
        if x >= self.width || y >= self.height || coverage == 0 {
            return;
        }
        let offset = self.offset(x, y);
        let cov = coverage as u32;
        let src_a = (src[3] as u32 * cov + 127) / 255;
        if src_a == 0 {
            return;
        }
        let inv = 255 - src_a;
        let dst = &mut self.pixels[offset..offset + 4];
        for channel in 0..4 {
            let s = (src[channel] as u32 * cov + 127) / 255;
            let d = dst[channel] as u32;
            dst[channel] = (s + (d * inv + 127) / 255).min(255) as u8;
        }
    }

    /// Wraps the pixels for the renderer; `scale` is the output scale the image was
    /// rasterised for (so its logical size is `width / scale`).
    pub fn to_memory_buffer(&self, scale: i32) -> MemoryRenderBuffer {
        MemoryRenderBuffer::from_slice(
            &self.pixels,
            Fourcc::Argb8888,
            (self.width as i32, self.height as i32),
            scale.max(1),
            Transform::Normal,
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colours() {
        assert_eq!(Rgba::parse("#ff8000").unwrap(), Rgba::rgb(255, 128, 0));
        assert_eq!(Rgba::parse("ff800080").unwrap(), Rgba::rgba(255, 128, 0, 128));
        assert_eq!(Rgba::parse("#f80").unwrap(), Rgba::rgb(255, 136, 0));
        assert_eq!(Rgba::parse("#f808").unwrap(), Rgba::rgba(255, 136, 0, 136));
        assert!(Rgba::parse("#ff800").is_err());
        assert!(Rgba::parse("#gg0000").is_err());
        assert!(Rgba::parse("").is_err());
    }

    #[test]
    fn premultiplies_in_memory_order() {
        assert_eq!(Rgba::rgba(255, 128, 0, 255).premultiplied_bytes(), [0, 128, 255, 255]);
        assert_eq!(Rgba::rgba(255, 128, 0, 0).premultiplied_bytes(), [0, 0, 0, 0]);
        assert_eq!(Rgba::rgba(200, 100, 50, 128).premultiplied_bytes(), [25, 50, 100, 128]);
        let c = Rgba::rgba(255, 0, 0, 128).to_color32f();
        assert!((c.r() - 128.0 / 255.0).abs() < 1e-6 && c.g() == 0.0 && (c.a() - 128.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn blending_is_source_over() {
        let mut image = Image::new(2, 1);
        image.blend(0, 0, [0, 0, 255, 255], 255);
        assert_eq!(&image.pixels[0..4], &[0, 0, 255, 255]);
        // Half coverage of an opaque white pixel over transparent = half-transparent white.
        image.blend(1, 0, [255, 255, 255, 255], 128);
        assert_eq!(&image.pixels[4..8], &[128, 128, 128, 128]);
        // Over the red pixel: red keeps (1 - 0.5) of its value.
        image.blend(0, 0, [255, 255, 255, 255], 128);
        assert_eq!(&image.pixels[0..4], &[128, 128, 255, 255]);
        // Out of range is ignored.
        image.blend(5, 5, [255, 255, 255, 255], 255);
        assert_eq!(image.len(), 8);
    }
}
