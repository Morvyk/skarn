//! Screenshots as PNG files.
//!
//! A screenshot is written as an 8-bit sRGB PNG: RGB for a monitor, whose frames are opaque, and
//! RGBA for a window, whose frames may be translucent. `wl_shm` pixels carry premultiplied alpha,
//! which PNG does not, so a window's pixels are divided by their alpha first. The file goes to
//! `Screenshots` in the user's pictures directory ([`screenshots_dir`]), named after the local
//! time as GNOME names screenshots ([`file_name`]); a name that is taken already (two screenshots
//! in one second) gets a number, and no file is ever overwritten.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};

use crate::media::api::Image;

/// The folder in the pictures directory that screenshots go to.
pub const SCREENSHOTS: &str = "Screenshots";

/// How many numbered names are tried for a screenshot whose name is taken.
const MAX_COPIES: u32 = 100;

/// Where screenshots go: `Screenshots` in the pictures directory (`XDG_PICTURES_DIR` in
/// `user-dirs.dirs`), else in the home directory, which is also what a pictures directory the
/// user did without is. `None` without either.
pub fn screenshots_dir() -> Option<PathBuf> {
    dirs::picture_dir()
        .or_else(dirs::home_dir)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(SCREENSHOTS))
}

/// The name of a screenshot taken at `time`: `Screenshot from 2026-09-23 17-04-05.png`, and for
/// `copy` 2 and later `Screenshot from 2026-09-23 17-04-05 - 2.png`.
pub fn file_name(time: &DateTime<Local>, copy: u32) -> String {
    let taken = time.format("%Y-%m-%d %H-%M-%S");
    if copy <= 1 {
        format!("Screenshot from {taken}.png")
    } else {
        format!("Screenshot from {taken} - {copy}.png")
    }
}

/// Writes `image`, taken at `time`, as a new PNG file in `dir`, which is made if it is missing,
/// and returns the file's path. A file that could not be written whole is removed again.
pub fn save(image: &Image, dir: &Path, time: &DateTime<Local>) -> io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let (path, file) = create(dir, time)?;
    let mut out = BufWriter::new(file);
    let written = encode(image, &mut out)
        .map_err(io::Error::other)
        .and_then(|()| out.flush());
    if let Err(err) = written {
        let _ = fs::remove_file(&path);
        return Err(io::Error::new(
            err.kind(),
            format!("cannot write {}: {err}", path.display()),
        ));
    }
    Ok(path)
}

/// A new file in `dir` for a screenshot taken at `time`, under the first name not taken.
fn create(dir: &Path, time: &DateTime<Local>) -> io::Result<(PathBuf, File)> {
    for copy in 1..=MAX_COPIES {
        let path = dir.join(file_name(time, copy));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        format!("{MAX_COPIES} screenshots of the same second in {}", dir.display()),
    ))
}

/// Encodes `image` as a PNG into `out`.
pub fn encode(image: &Image, out: impl Write) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(out, image.width, image.height);
    encoder.set_color(if image.alpha {
        png::ColorType::Rgba
    } else {
        png::ColorType::Rgb
    });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    // Screenshots are large and mostly flat: the fast compression makes them small enough.
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&rows(image))?;
    writer.finish()
}

/// The pixels of `image` as PNG has them: row after row without padding, red, green, blue and,
/// with alpha, the alpha, which the colours are no longer multiplied by.
fn rows(image: &Image) -> Vec<u8> {
    let channels = if image.alpha { 4 } else { 3 };
    let mut data = Vec::with_capacity(image.width as usize * image.height as usize * channels);
    for y in 0..image.height {
        for x in 0..image.width {
            let [red, green, blue, alpha] = image.pixel(x, y).unwrap_or_default();
            if image.alpha {
                data.extend_from_slice(&[
                    straight(red, alpha),
                    straight(green, alpha),
                    straight(blue, alpha),
                    alpha,
                ]);
            } else {
                data.extend_from_slice(&[red, green, blue]);
            }
        }
    }
    data
}

/// `value`, multiplied by `alpha`, divided by it again (rounded); nothing where nothing shows.
fn straight(value: u8, alpha: u8) -> u8 {
    match alpha {
        0 => 0,
        255 => value,
        alpha => ((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8,
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use chrono::TimeZone;

    use super::*;
    use crate::media::api::PixelOrder;

    /// A 2x2 image with a padded stride: B G R X in memory, or R G B A.
    fn image(order: PixelOrder, alpha: bool) -> Image {
        let data = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 0, 0, 0, 0, //
            70, 80, 90, 128, 1, 2, 3, 0, 0, 0, 0, 0,
        ];
        Image {
            width: 2,
            height: 2,
            stride: 12,
            order,
            alpha,
            data,
        }
    }

    /// The pixels of a PNG, and its colour type.
    fn decode(png: &[u8]) -> (Vec<u8>, png::ColorType) {
        let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        data.truncate(info.buffer_size());
        (data, info.color_type)
    }

    #[test]
    fn a_monitor_is_rgb_and_a_window_straight_rgba() {
        // An opaque frame in XRGB8888: the padding goes, the channels in RGB order.
        let mut png = Vec::new();
        encode(&image(PixelOrder::Bgra, false), &mut png).unwrap();
        let (data, colour) = decode(&png);
        assert_eq!(colour, png::ColorType::Rgb);
        assert_eq!(data, [30, 20, 10, 60, 50, 40, 90, 80, 70, 3, 2, 1]);

        // A translucent one in ABGR8888: divided by its alpha, and nothing where nothing shows.
        let mut png = Vec::new();
        encode(&image(PixelOrder::Rgba, true), &mut png).unwrap();
        let (data, colour) = decode(&png);
        assert_eq!(colour, png::ColorType::Rgba);
        assert_eq!(data, [10, 20, 30, 255, 40, 50, 60, 255, 139, 159, 179, 128, 0, 0, 0, 0]);
        assert_eq!(
            (straight(64, 128), straight(128, 128), straight(200, 100)),
            (128, 255, 255)
        );
    }

    #[test]
    fn screenshots_are_named_after_the_time_and_never_overwritten() {
        let time = Local.with_ymd_and_hms(2026, 9, 23, 17, 4, 5).unwrap();
        assert_eq!(file_name(&time, 1), "Screenshot from 2026-09-23 17-04-05.png");
        assert_eq!(file_name(&time, 3), "Screenshot from 2026-09-23 17-04-05 - 3.png");

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Pictures").join(SCREENSHOTS);
        let first = save(&image(PixelOrder::Bgra, false), &dir, &time).unwrap();
        let second = save(&image(PixelOrder::Bgra, false), &dir, &time).unwrap();
        assert_eq!(first, dir.join("Screenshot from 2026-09-23 17-04-05.png"));
        assert_eq!(second, dir.join("Screenshot from 2026-09-23 17-04-05 - 2.png"));
        let (data, _) = decode(&fs::read(&second).unwrap());
        assert_eq!(data.len(), 2 * 2 * 3);

        // A directory that cannot be made is an error, and leaves nothing behind.
        let blocked = root.path().join("file");
        fs::write(&blocked, b"").unwrap();
        assert!(save(&image(PixelOrder::Bgra, false), &blocked.join("x"), &time).is_err());
    }
}
