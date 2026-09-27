//! Images the harness reads (readbacks, stills, captures): PNG decoding, pixel probes with
//! tolerances, and the transfer functions to reason about them (04 TD11: pixels are probed,
//! never compared with golden images of text).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;

/// An 8-bit colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    /// Whether every channel is within `tolerance` of `other`'s.
    pub fn near(self, other: Rgb, tolerance: u8) -> bool {
        self.0.abs_diff(other.0) <= tolerance
            && self.1.abs_diff(other.1) <= tolerance
            && self.2.abs_diff(other.2) <= tolerance
    }

    /// `#rrggbb`.
    pub fn hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

/// A decoded image: RGB samples of 8 or 16 bits (alpha dropped), row by row from the top.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// 8 or 16.
    pub depth: u8,
    /// Three samples a pixel.
    samples: Vec<u16>,
}

impl Image {
    /// Reads a PNG file.
    pub fn load(path: &Path) -> Result<Image, String> {
        let bytes = std::fs::read(path).map_err(|err| format!("cannot read {}: {err}", path.display()))?;
        Image::decode(&bytes).map_err(|err| format!("{}: {err}", path.display()))
    }

    /// Decodes a PNG: grey, RGB or RGBA (grey and alpha are turned into RGB), 8 or 16 bits.
    pub fn decode(bytes: &[u8]) -> Result<Image, String> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        // Expand palettes and low bit depths, but keep 16 bits.
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().map_err(|err| format!("not a PNG: {err}"))?;
        let size = reader.output_buffer_size().ok_or("the PNG is too large")?;
        let mut buf = vec![0; size];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|err| format!("bad PNG data: {err}"))?;
        let depth = match info.bit_depth {
            png::BitDepth::Sixteen => 16,
            _ => 8,
        };
        let channels = match info.color_type {
            png::ColorType::Grayscale => 1,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            png::ColorType::Indexed => return Err("an indexed PNG was not expanded".into()),
        };
        let bytes_per_sample = if depth == 16 { 2 } else { 1 };
        let mut samples = Vec::with_capacity(info.width as usize * info.height as usize * 3);
        for row in buf[..info.buffer_size()].chunks_exact(info.line_size) {
            for pixel in row.chunks_exact(channels * bytes_per_sample).take(info.width as usize) {
                let sample = |i: usize| {
                    if depth == 16 {
                        u16::from_be_bytes([pixel[2 * i], pixel[2 * i + 1]])
                    } else {
                        u16::from(pixel[i])
                    }
                };
                match channels {
                    1 | 2 => samples.extend([sample(0); 3]),
                    _ => samples.extend([sample(0), sample(1), sample(2)]),
                }
            }
        }
        Ok(Image {
            width: info.width,
            height: info.height,
            depth,
            samples,
        })
    }

    /// An 8-bit image from RGB bytes.
    pub fn from_rgb8(width: u32, height: u32, rgb: &[u8]) -> Image {
        assert_eq!(rgb.len(), width as usize * height as usize * 3);
        Image {
            width,
            height,
            depth: 8,
            samples: rgb.iter().map(|&b| u16::from(b)).collect(),
        }
    }

    /// The samples of the pixel at `(x, y)`, at the image's depth.
    pub fn samples(&self, x: u32, y: u32) -> [u16; 3] {
        assert!(
            x < self.width && y < self.height,
            "({x}, {y}) is outside {}x{}",
            self.width,
            self.height
        );
        let i = (y as usize * self.width as usize + x as usize) * 3;
        [self.samples[i], self.samples[i + 1], self.samples[i + 2]]
    }

    /// The pixel at `(x, y)` in 8 bits (a 16-bit image's samples rounded).
    pub fn pixel(&self, x: u32, y: u32) -> Rgb {
        let [r, g, b] = self.samples(x, y);
        let to8 = |v: u16| {
            if self.depth == 16 {
                ((u32::from(v) * 255 + 32767) / 65535) as u8
            } else {
                v as u8
            }
        };
        Rgb(to8(r), to8(g), to8(b))
    }

    /// Every pixel in 8 bits, row by row.
    pub fn pixels(&self) -> impl Iterator<Item = Rgb> + '_ {
        (0..self.height).flat_map(move |y| (0..self.width).map(move |x| self.pixel(x, y)))
    }

    /// The fraction of pixels for which `test` holds (0 for an empty image).
    pub fn fraction(&self, test: impl Fn(Rgb) -> bool) -> f64 {
        let total = u64::from(self.width) * u64::from(self.height);
        if total == 0 {
            return 0.0;
        }
        self.pixels().filter(|&p| test(p)).count() as f64 / total as f64
    }

    /// Whether every pixel is within `tolerance` of `colour`.
    pub fn all_near(&self, colour: Rgb, tolerance: u8) -> bool {
        self.pixels().all(|p| p.near(colour, tolerance))
    }

    /// The part of the image in the rectangle (clipped to the image).
    pub fn crop(&self, x: u32, y: u32, width: u32, height: u32) -> Image {
        let x_end = (x + width).min(self.width);
        let y_end = (y + height).min(self.height);
        let mut samples = Vec::new();
        for row in y..y_end {
            for column in x..x_end {
                samples.extend(self.samples(column, row));
            }
        }
        Image {
            width: x_end.saturating_sub(x),
            height: y_end.saturating_sub(y),
            depth: self.depth,
            samples,
        }
    }

    /// The pixels where two images of the same size differ by more than `tolerance`, skipping
    /// those `ignore` says to (the pointer's square, say).
    pub fn differences(&self, other: &Image, tolerance: u8, ignore: impl Fn(u32, u32) -> bool) -> Vec<(u32, u32)> {
        assert_eq!(
            (self.width, self.height),
            (other.width, other.height),
            "the images differ in size"
        );
        let mut out = Vec::new();
        for y in 0..self.height {
            for x in 0..self.width {
                if !ignore(x, y) && !self.pixel(x, y).near(other.pixel(x, y), tolerance) {
                    out.push((x, y));
                }
            }
        }
        out
    }

    /// A summary for failure messages: the size, the depth and the most common colours.
    pub fn describe(&self) -> String {
        let mut counts: HashMap<Rgb, u64> = HashMap::new();
        for pixel in self.pixels() {
            *counts.entry(pixel).or_default() += 1;
        }
        let mut common: Vec<_> = counts.into_iter().collect();
        common.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.hex().cmp(&b.0.hex())));
        let total = (u64::from(self.width) * u64::from(self.height)).max(1);
        let mut text = format!("{}x{} {}-bit;", self.width, self.height, self.depth);
        for (colour, count) in common.iter().take(5) {
            let _ = write!(text, " {} {:.1}%", colour.hex(), *count as f64 * 100.0 / total as f64);
        }
        if common.len() > 5 {
            let _ = write!(text, " (+{} more colours)", common.len() - 5);
        }
        text
    }

    /// Writes the image as a PNG (for a failed test's artefacts).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let file = std::fs::File::create(path).map_err(|err| format!("{}: {err}", path.display()))?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        let data: Vec<u8> = if self.depth == 16 {
            encoder.set_depth(png::BitDepth::Sixteen);
            self.samples.iter().flat_map(|s| s.to_be_bytes()).collect()
        } else {
            encoder.set_depth(png::BitDepth::Eight);
            self.samples.iter().map(|&s| s as u8).collect()
        };
        let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
        writer.write_image_data(&data).map_err(|err| err.to_string())
    }
}

/// The sRGB transfer function: encoded [0, 1] → linear [0, 1].
pub fn srgb_to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear [0, 1] → sRGB-encoded [0, 1].
pub fn linear_to_srgb(v: f64) -> f64 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

const PQ_M1: f64 = 2610.0 / 16384.0;
const PQ_M2: f64 = 2523.0 / 4096.0 * 128.0;
const PQ_C1: f64 = 3424.0 / 4096.0;
const PQ_C2: f64 = 2413.0 / 4096.0 * 32.0;
const PQ_C3: f64 = 2392.0 / 4096.0 * 32.0;

/// SMPTE ST 2084: a PQ-encoded value [0, 1] → cd/m² (0 … 10 000).
pub fn pq_to_nits(v: f64) -> f64 {
    let p = v.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    10_000.0 * ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1)
}

/// cd/m² → a PQ-encoded value [0, 1].
pub fn nits_to_pq(nits: f64) -> f64 {
    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_bytes(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            encoder.write_header().unwrap().write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn decodes_rgb_rgba_and_16_bit() {
        let rgb = Image::decode(&png_bytes(
            2,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Eight,
            &[1, 2, 3, 4, 5, 6],
        ))
        .unwrap();
        assert_eq!((rgb.width, rgb.height, rgb.depth), (2, 1, 8));
        assert_eq!(rgb.pixel(1, 0), Rgb(4, 5, 6));

        let rgba = Image::decode(&png_bytes(
            1,
            1,
            png::ColorType::Rgba,
            png::BitDepth::Eight,
            &[9, 8, 7, 0],
        ))
        .unwrap();
        assert_eq!(rgba.pixel(0, 0), Rgb(9, 8, 7));

        let deep = Image::decode(&png_bytes(
            1,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Sixteen,
            &[0xff, 0xff, 0x80, 0x00, 0, 0],
        ))
        .unwrap();
        assert_eq!(deep.depth, 16);
        assert_eq!(deep.samples(0, 0), [0xffff, 0x8000, 0]);
        assert_eq!(deep.pixel(0, 0), Rgb(255, 128, 0));
    }

    #[test]
    fn probes_and_crops() {
        let image = Image::from_rgb8(2, 2, &[255, 0, 0, 255, 0, 0, 250, 3, 0, 0, 0, 255]);
        assert_eq!(image.fraction(|p| p.near(Rgb(255, 0, 0), 5)), 0.75);
        assert!(!image.all_near(Rgb(255, 0, 0), 5));
        let top = image.crop(0, 0, 2, 1);
        assert!(top.all_near(Rgb(255, 0, 0), 0));
        assert_eq!(image.crop(1, 1, 5, 5).pixel(0, 0), Rgb(0, 0, 255));
        let other = Image::from_rgb8(2, 2, &[255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 255]);
        assert_eq!(image.differences(&other, 1, |_, _| false), vec![(0, 1)]);
        assert!(image.differences(&other, 5, |_, _| false).is_empty());
        assert!(image.differences(&other, 0, |x, y| (x, y) == (0, 1)).is_empty());
        assert!(
            image.describe().starts_with("2x2 8-bit; #ff0000 50.0%"),
            "{}",
            image.describe()
        );
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let image = Image::from_rgb8(1, 2, &[1, 2, 3, 4, 5, 6]);
        let path = dir.path().join("x.png");
        image.save(&path).unwrap();
        assert_eq!(Image::load(&path).unwrap(), image);
    }

    #[test]
    fn transfer_functions_invert() {
        for v in [0.0, 0.01, 0.2, 0.5, 0.9, 1.0] {
            assert!((linear_to_srgb(srgb_to_linear(v)) - v).abs() < 1e-9);
            // PQ's zero is 7e-7 cd/m² above 0, not exactly 0.
            assert!((nits_to_pq(pq_to_nits(v)) - v).abs() < 1e-6);
        }
        assert!((pq_to_nits(1.0) - 10_000.0).abs() < 1e-6);
        // 203 cd/m² (SDR white on an HDR output) is PQ 0.58.
        assert!((nits_to_pq(203.0) - 0.58).abs() < 0.005);
    }
}
