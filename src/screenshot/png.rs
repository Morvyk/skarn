//! The screenshot's PNG (03 §9.1, SH-20): 8-bit sRGB, RGB when every pixel is opaque, else RGBA
//! with straight alpha. No cICP: the file is SDR whatever the screen was (contract U3), and the
//! sRGB chunk says so to every viewer.
//!
//! Encoding runs on the worker (`skarn-screenshot`); rows are converted and streamed one at a
//! time, so a 4K screenshot costs no second full-size buffer.
//!
//! With `[screenshot] hdr` a screenshot with HDR content in it gets a second file ([`encode_hdr`]):
//! the picture as the screen in HDR mode showed it, 16 bits a channel, PQ with BT.2020 primaries,
//! which its `cICP` chunk says. The file above stays what it is.

use std::io::Write;

use crate::{
    color::math::{convert_pixel, Conversion},
    screenshot::config::PngCompression,
};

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

/// Pixels of an HDR picture for the worker: what a screen in HDR mode showed, as its framebuffer
/// holds it. Premultiplied RGBA half floats (little-endian), PQ-encoded with BT.2020 primaries,
/// rows packed, top-down.
#[derive(Clone, Debug, PartialEq)]
pub struct HdrImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    /// Every pixel is opaque (outputs, regions): the PNG is RGB.
    pub opaque: bool,
    /// How sRGB becomes this picture's encoding: the conversion of the screen it is of. What the
    /// editor drew on the screenshot is laid over this picture through it, as the screen showed
    /// the drawing.
    pub sdr: Conversion,
}

impl HdrImage {
    /// Bytes per pixel: four half floats.
    pub const PIXEL: usize = 8;

    /// Bytes per row.
    pub fn stride(&self) -> usize {
        self.width as usize * Self::PIXEL
    }
}

/// The `cICP` chunk of an HDR picture: BT.2020 primaries (9), PQ (16), RGB (0), full range (1).
pub const CICP_PQ_BT2020: [u8; 4] = [9, 16, 0, 1];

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

/// An IEEE half float as a float.
fn half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let mantissa = f32::from(bits & 0x3ff);
    match exponent {
        0 => sign * mantissa * 2f32.powi(-24),
        0x1f if mantissa == 0.0 => sign * f32::INFINITY,
        0x1f => f32::NAN,
        exponent => sign * (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15),
    }
}

/// A signal in [0, 1] as a 16-bit sample (what is not a number, and what is below 0, is 0).
fn sample(value: f32) -> u16 {
    if value.is_nan() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * 65535.0).round() as u16
}

/// Encodes `image` as a screenshot's HDR picture: 16 bits a channel, RGB when `opaque`, else
/// RGBA with straight alpha; the samples are the screen's own PQ signal, rounded to 16 bits and
/// not converted; a `cICP` chunk ([`CICP_PQ_BT2020`]) says what they are, and "Software" is as in
/// [`encode`].
///
/// `overlay` is what the editor drew, premultiplied sRGB RGBA8 of the image's size, transparent
/// where nothing was drawn: it is laid over the picture, converted as the screen showed it
/// ([`HdrImage::sdr`]). Where it is transparent the picture's samples are untouched.
pub fn encode_hdr(
    image: &HdrImage,
    overlay: Option<&[u8]>,
    compression: PngCompression,
    out: impl Write,
) -> Result<(), png::EncodingError> {
    let invalid = |message: String| {
        png::EncodingError::IoError(std::io::Error::new(std::io::ErrorKind::InvalidInput, message))
    };
    let stride = image.stride();
    let (width, height) = (image.width as usize, image.height as usize);
    if image.pixels.len() != stride * height {
        return Err(invalid(format!(
            "{} bytes of pixels for a {}×{} HDR image",
            image.pixels.len(),
            image.width,
            image.height
        )));
    }
    if overlay.is_some_and(|overlay| overlay.len() != width * height * 4) {
        return Err(invalid(format!("an overlay of another size than the {width}×{height} HDR image")));
    }
    let mut encoder = png::Encoder::new(out, image.width, image.height);
    encoder.set_color(if image.opaque {
        png::ColorType::Rgb
    } else {
        png::ColorType::Rgba
    });
    encoder.set_depth(png::BitDepth::Sixteen);
    encoder.set_compression(self::compression(compression));
    encoder.add_text_chunk("Software".into(), format!("Skarn {}", env!("CARGO_PKG_VERSION")))?;
    let mut writer = encoder.write_header()?;
    writer.write_chunk(png::chunk::cICP, &CICP_PQ_BT2020)?;
    let mut stream = writer.stream_writer()?;
    // Every half float there is, once: a pixel is then four lookups.
    let halves: Vec<f32> = (0..=u16::MAX).map(half).collect();
    let channels = if image.opaque { 3 } else { 4 };
    let mut row = Vec::with_capacity(width * channels * 2);
    for (y, source) in image.pixels.chunks_exact(stride.max(1)).take(height).enumerate() {
        row.clear();
        let drawn = overlay.map(|overlay| &overlay[y * width * 4..(y + 1) * width * 4]);
        for (x, pixel) in source.chunks_exact(HdrImage::PIXEL).enumerate() {
            let channel = |index: usize| halves[usize::from(u16::from_le_bytes([pixel[index * 2], pixel[index * 2 + 1]]))];
            let mut rgba = [channel(0), channel(1), channel(2), channel(3)];
            if let Some(over) = drawn.map(|drawn| &drawn[x * 4..x * 4 + 4]).filter(|over| over[3] != 0) {
                let over = convert_pixel(&image.sdr, [over[0], over[1], over[2], over[3]].map(|byte| f32::from(byte) / 255.0));
                let under = 1.0 - over[3];
                for (value, over) in rgba.iter_mut().zip(over) {
                    *value = over + *value * under;
                }
            }
            if image.opaque {
                for value in &rgba[..3] {
                    row.extend_from_slice(&sample(*value).to_be_bytes());
                }
            } else {
                let alpha = if rgba[3].is_nan() { 0.0 } else { rgba[3].clamp(0.0, 1.0) };
                for value in &rgba[..3] {
                    let straight = if alpha > 0.0 { *value / alpha } else { 0.0 };
                    row.extend_from_slice(&sample(straight).to_be_bytes());
                }
                row.extend_from_slice(&sample(alpha).to_be_bytes());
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

    /// A half float with `value`'s bits, rounded to nearest (the tests' values are no subnormals).
    fn to_half(value: f32) -> u16 {
        if value.is_nan() {
            return 0x7e00;
        }
        let bits = value.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        if exponent <= 0 {
            return sign;
        }
        let mantissa = bits & 0x7f_ffff;
        let mut half = (u32::from(sign) | ((exponent as u32) << 10) | (mantissa >> 13)) as u16;
        if mantissa & 0x1000 != 0 {
            half += 1;
        }
        half
    }

    /// An HDR image `width` wide of `texels` (premultiplied R, G, B, A), with no conversion for
    /// an overlay.
    fn hdr(width: u32, texels: &[[f32; 4]], opaque: bool) -> HdrImage {
        HdrImage {
            width,
            height: texels.len() as u32 / width,
            pixels: texels
                .iter()
                .flatten()
                .flat_map(|value| to_half(*value).to_le_bytes())
                .collect(),
            opaque,
            sdr: Conversion::IDENTITY,
        }
    }

    /// The 16-bit samples of a decoded picture.
    fn samples(pixels: &[u8]) -> Vec<u16> {
        pixels.chunks_exact(2).map(|sample| u16::from_be_bytes([sample[0], sample[1]])).collect()
    }

    fn encoded(image: &HdrImage, overlay: Option<&[u8]>) -> Vec<u8> {
        let mut bytes = Vec::new();
        encode_hdr(image, overlay, PngCompression::Fast, &mut bytes).unwrap();
        bytes
    }

    /// The HDR picture is the screen's own PQ signal at 16 bits, not converted, and says what it
    /// is: PQ, BT.2020, full range.
    #[test]
    fn the_hdr_picture_holds_the_screen_s_signal_and_says_what_it_is() {
        let texels = [
            [0.0, 0.25, 0.5, 1.0],
            [0.75, 1.0, 0.58, 1.0],
            // What no screen shows: clamped, and nothing where there is no number.
            [1.5, -0.25, f32::NAN, 1.0],
            [0.1, 0.2, 0.3, 1.0],
        ];
        let image = hdr(2, &texels, true);
        let (frame, pixels, info) = decode(&encoded(&image, None));
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(frame.bit_depth, png::BitDepth::Sixteen);
        assert_eq!((frame.width, frame.height), (2, 2));
        let cicp = info.coding_independent_code_points.expect("a cICP chunk");
        assert_eq!(
            (
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image
            ),
            (9, 16, 0, true)
        );
        assert_eq!(info.srgb, None, "it is not sRGB and does not say so");
        assert!(info.uncompressed_latin1_text.iter().any(|chunk| chunk.keyword == "Software"));

        let decoded = samples(&pixels);
        // Each sample is the half float the screen held, as 16 bits.
        let expected: Vec<u16> = texels
            .iter()
            .flat_map(|texel| texel[..3].iter().map(|value| sample(half(to_half(*value)))))
            .collect();
        assert_eq!(decoded, expected);
        // And those are the values themselves.
        assert_eq!(&decoded[..6], [0, 16384, 32768, 49151, 65535, sample(half(to_half(0.58)))]);
        assert_eq!(&decoded[6..9], [65535, 0, 0]);
        // Every compression holds the same samples.
        for level in [PngCompression::Balanced, PngCompression::High] {
            let mut bytes = Vec::new();
            encode_hdr(&image, None, level, &mut bytes).unwrap();
            assert_eq!(samples(&decode(&bytes).1), decoded);
        }
    }

    #[test]
    fn a_translucent_hdr_picture_is_straight_rgba() {
        let image = hdr(3, &[[0.25, 0.125, 0.0, 0.5], [0.0, 0.0, 0.0, 0.0], [0.5, 0.5, 0.5, 1.0]], false);
        let (frame, pixels, _) = decode(&encoded(&image, None));
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        assert_eq!(frame.bit_depth, png::BitDepth::Sixteen);
        assert_eq!(
            samples(&pixels),
            [32768, 16384, 0, 32768, 0, 0, 0, 0, 32768, 32768, 32768, 65535]
        );
    }

    /// What the editor drew lies over the picture as the screen showed it: converted from sRGB by
    /// the screen's own conversion, and nothing of the picture changes where nothing was drawn.
    #[test]
    fn a_drawing_lies_over_the_hdr_picture_as_the_screen_showed_it() {
        use crate::color::{math::conversion, ImageDescription, OutputColorState, SdrTransfer};
        let state = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Gamma22);
        let sdr = conversion(&ImageDescription::SDR_SRGB, &state);
        let under = [0.75f32, 0.5, 0.25, 1.0];
        let image = HdrImage {
            sdr,
            ..hdr(4, &[under; 4], true)
        };
        // Nothing; opaque red; white covering half; opaque white.
        let overlay = [0, 0, 0, 0, 255, 0, 0, 255, 128, 128, 128, 128, 255, 255, 255, 255];
        let decoded = samples(&decode(&encoded(&image, Some(&overlay))).1);
        let held: Vec<u16> = under[..3].iter().map(|value| sample(half(to_half(*value)))).collect();
        assert_eq!(&decoded[..3], held, "where nothing is drawn the picture is untouched");
        assert_eq!(decoded[..3], samples(&decode(&encoded(&image, None)).1)[..3]);

        let red = convert_pixel(&sdr, [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(&decoded[3..6], [sample(red[0]), sample(red[1]), sample(red[2])]);
        let cover = 128.0 / 255.0;
        let white = convert_pixel(&sdr, [cover; 4]);
        for channel in 0..3 {
            let mixed = white[channel] + half(to_half(under[channel])) * (1.0 - cover);
            assert_eq!(decoded[6 + channel], sample(mixed));
        }
        // White is the screen's SDR white: 203 cd/m², which is 58 % of the PQ signal.
        for value in &decoded[9..12] {
            assert!((f32::from(*value) / 65535.0 - 0.5807).abs() < 0.002, "{value}");
        }

        // An overlay of another size is refused, as a short buffer is.
        let mut out = Vec::new();
        assert!(encode_hdr(&image, Some(&overlay[..12]), PngCompression::Fast, &mut out).is_err());
        let mut short = image.clone();
        short.pixels.truncate(8);
        assert!(encode_hdr(&short, None, PngCompression::Fast, &mut out).is_err());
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
