//! The screenshot's PNG (03 §9.1, SH-20): 8-bit sRGB, RGB when every pixel is opaque, else RGBA
//! with straight alpha. No cICP: the file is SDR whatever the screen was (contract U3), and the
//! sRGB chunk says so to every viewer.
//!
//! Encoding runs on the worker (`skarn-screenshot`); rows are converted and streamed one at a
//! time, so a 4K screenshot costs no second full-size buffer.

use std::io::Write;

use crate::screenshot::config::PngCompression;

/// Pixels for the worker: premultiplied RGBA8, rows packed, top-down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// Every pixel is opaque (outputs, regions): the PNG is RGB.
    pub opaque: bool,
}

impl RgbaImage {
    /// A transparent image of `width` × `height`.
    #[allow(dead_code)] // Used by the readback (SHOT.4) and the tests.
    pub fn new(width: u32, height: u32, opaque: bool) -> RgbaImage {
        RgbaImage {
            width,
            height,
            pixels: vec![0; width as usize * height as usize * 4],
            opaque,
        }
    }

    /// Bytes per row.
    pub fn stride(&self) -> usize {
        self.width as usize * 4
    }
}

/// The `png` crate's level for `[screenshot] png_compression` (fast is fdeflate).
pub fn compression(level: PngCompression) -> png::Compression {
    match level {
        PngCompression::Fast => png::Compression::Fast,
        PngCompression::Balanced => png::Compression::Balanced,
        PngCompression::High => png::Compression::High,
    }
}

/// Encodes `image` (SH-20): RGB when `opaque`, else RGBA with straight alpha (`value × 255 /
/// alpha`, rounded, as `portal/src/screenshot/png.rs` does); 8-bit; an sRGB chunk (perceptual); a
/// `tEXt` "Software" = "Skarn <version>"; no cICP.
pub fn encode(image: &RgbaImage, compression: PngCompression, out: impl Write) -> Result<(), png::EncodingError> {
    let stride = image.stride();
    if image.pixels.len() != stride * image.height as usize {
        return Err(png::EncodingError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{} bytes of pixels for a {}×{} image",
                image.pixels.len(),
                image.width,
                image.height
            ),
        )));
    }
    let mut encoder = png::Encoder::new(out, image.width, image.height);
    encoder.set_color(if image.opaque {
        png::ColorType::Rgb
    } else {
        png::ColorType::Rgba
    });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    encoder.set_compression(self::compression(compression));
    encoder.add_text_chunk("Software".into(), format!("Skarn {}", env!("CARGO_PKG_VERSION")))?;
    let mut writer = encoder.write_header()?;
    let mut stream = writer.stream_writer()?;
    let channels = if image.opaque { 3 } else { 4 };
    let mut row = Vec::with_capacity(image.width as usize * channels);
    for source in image.pixels.chunks_exact(stride.max(1)).take(image.height as usize) {
        row.clear();
        for pixel in source.chunks_exact(4) {
            let [r, g, b, a] = [pixel[0], pixel[1], pixel[2], pixel[3]];
            if image.opaque {
                row.extend_from_slice(&[r, g, b]);
            } else {
                row.extend_from_slice(&[straight(r, a), straight(g, a), straight(b, a), a]);
            }
        }
        stream.write_all(&row)?;
    }
    stream.finish()?;
    Ok(())
}

/// Encodes into a new buffer.
pub fn encode_to_vec(image: &RgbaImage, compression: PngCompression) -> Result<Vec<u8>, png::EncodingError> {
    let mut out = Vec::new();
    encode(image, compression, &mut out)?;
    Ok(out)
}

/// A premultiplied `value` over `alpha`, divided out again (rounded); nothing where nothing shows.
pub fn straight(value: u8, alpha: u8) -> u8 {
    match alpha {
        0 => 0,
        255 => value,
        alpha => ((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> (png::OutputInfo, Vec<u8>, png::Info<'static>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        buf.truncate(frame.buffer_size());
        let info = reader.info().clone();
        (frame, buf, info)
    }

    /// A 3×2 image: a gradient, with alpha when `opaque` is false.
    fn image(opaque: bool) -> RgbaImage {
        let mut image = RgbaImage::new(3, 2, opaque);
        for (i, pixel) in image.pixels.chunks_exact_mut(4).enumerate() {
            let a = if opaque { 255 } else { [255, 128, 1, 0, 200, 77][i] };
            let premul = |c: u32| ((c * a as u32 + 127) / 255) as u8;
            pixel.copy_from_slice(&[premul(40 * i as u32), premul(250 - 30 * i as u32), premul(7), a]);
        }
        image
    }

    #[test]
    fn opaque_is_rgb() {
        let image = image(true);
        let bytes = encode_to_vec(&image, PngCompression::Balanced).unwrap();
        let (frame, pixels, info) = decode(&bytes);
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(frame.bit_depth, png::BitDepth::Eight);
        assert_eq!((frame.width, frame.height), (3, 2));
        let expected: Vec<u8> = image.pixels.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        assert_eq!(pixels, expected);
        assert_eq!(info.srgb, Some(png::SrgbRenderingIntent::Perceptual));
        assert!(info.coding_independent_code_points.is_none());
        let software = info
            .uncompressed_latin1_text
            .iter()
            .find(|chunk| chunk.keyword == "Software")
            .unwrap();
        assert_eq!(software.text, format!("Skarn {}", env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn translucent_is_straight_rgba() {
        let image = image(false);
        let bytes = encode_to_vec(&image, PngCompression::Fast).unwrap();
        let (frame, pixels, _) = decode(&bytes);
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        for (source, decoded) in image.pixels.chunks_exact(4).zip(pixels.chunks_exact(4)) {
            let a = source[3];
            assert_eq!(decoded[3], a);
            for c in 0..3 {
                // The rounding rule exactly.
                let expected = match a {
                    0 => 0,
                    255 => source[c],
                    a => ((source[c] as u32 * 255 + a as u32 / 2) / a as u32).min(255) as u8,
                };
                assert_eq!(decoded[c], expected, "{source:?}");
            }
        }
        // Fully transparent pixels are all zero; opaque ones keep their values.
        assert_eq!(&pixels[12..16], [0, 0, 0, 0]);
        assert_eq!(&pixels[0..4], &image.pixels[0..4]);
    }

    #[test]
    fn every_compression_decodes_the_same() {
        let mut image = RgbaImage::new(97, 61, true);
        for (i, pixel) in image.pixels.chunks_exact_mut(4).enumerate() {
            pixel.copy_from_slice(&[(i % 251) as u8, (i * 7 % 256) as u8, (i / 97) as u8, 255]);
        }
        let decoded: Vec<Vec<u8>> = [PngCompression::Fast, PngCompression::Balanced, PngCompression::High]
            .into_iter()
            .map(|level| decode(&encode_to_vec(&image, level).unwrap()).1)
            .collect();
        assert_eq!(decoded[0], decoded[1]);
        assert_eq!(decoded[1], decoded[2]);
        assert_eq!(decoded[0].len(), 97 * 61 * 3);
    }

    #[test]
    fn a_short_buffer_is_an_error() {
        let mut image = RgbaImage::new(4, 4, true);
        image.pixels.truncate(10);
        assert!(encode_to_vec(&image, PngCompression::Fast).is_err());
    }
}
