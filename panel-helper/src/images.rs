//! The image pipeline (01 §5.6, §7.1, contract A8): every picture the panel shows that did not come
//! from Skarn's own icon theme is decoded here, in the unprivileged helper, and crosses the link as
//! decoded pixels in a sealed memfd. Skarn maps them and never parses a foreign image.
//!
//! * **Decoding** ([`decode`]): PNG, JPEG, WebP and BMP through `image` under [`Limits`] (the
//!   decoders refuse a larger picture before they allocate it), with the EXIF orientation applied;
//!   SVG through resvg with no text and no external or embedded images (an SVG may name any file,
//!   and the helper reads none on its behalf); a tray item's `IconPixmap` (ARGB32 in network byte
//!   order) and a notification's `image-data` (3 or 4 channels, 8 bits) checked field by field.
//!   Malformed or oversized input is an error, never a panic ([`fuzzing::decode`]).
//! * **Format**: premultiplied ARGB8888, bytes B, G, R, A, rows packed (`stride = width * 4`): what
//!   the kit uploads without conversion. Premultiplying happens before scaling, so edges between
//!   transparent and opaque pixels do not pick up the colour of the invisible ones.
//! * **Scaling** ([`Fit`]): to the physical size Skarn asked for, never past what the image's
//!   [`ImageUse`] allows, with fast_image_resize's Lanczos filter.
//! * **Identity** ([`Pixels::id`]): the first 16 bytes of SHA-256 over the format, the size and the
//!   rows. The same pixels always get the same id, however they were decoded.
//! * **Carrier** ([`seal`]): a memfd written with `write(2)` (the helper keeps no mapping), then
//!   sealed against shrinking, growing, writing and further sealing, so Skarn's mapping of it can
//!   never fault.
//! * **The blurred cover** ([`blurred_cover`]): a 64 px copy blurred by three box passes, which
//!   Skarn scales up bilinearly behind the media card (02 KR-11); [`box_blur`] for wallpapers.
//! * **The helper's side of the store** ([`Images`]): which ids Skarn holds (so nothing is sent
//!   twice), an LRU of recent pixels and the way to decode each again, the answers to Skarn's
//!   `ImageRelease` and `ImageWanted`, and the decoding permits of 01 §7.2 (two of the blocking
//!   pool's four threads).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex, MutexGuard};

use fast_image_resize::images::{Image as ResizeImage, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use resvg::{tiny_skia, usvg};
use rustix::fs::{MemfdFlags, SealFlags};
use sha2::{Digest, Sha256};
use skarn_panel_proto::common::Validate;
use skarn_panel_proto::panel::{ImageDef, ImageId, ImageUse};
use tokio::sync::{Semaphore, mpsc};

use crate::{ImageNotice, Publisher};

/// The format's name in [`Pixels::id`]'s hash: `DRM_FORMAT_ARGB8888`, premultiplied.
pub const FORMAT: &[u8] = b"ARGB8888 premultiplied";

/// How many decodes run at once: two of the blocking pool's four threads (01 §7.2), so desktop
/// scans and persistence writes are never starved by a burst of covers.
pub const DECODERS: usize = 2;

/// The bytes of pixels the helper keeps to answer `ImageWanted` without decoding again. Wallpapers
/// are larger than [`CACHE_ENTRY_MAX`] and are decoded again from their files.
pub const CACHE_BUDGET: usize = 64 * 1024 * 1024;

/// The largest image kept in the cache.
pub const CACHE_ENTRY_MAX: usize = 16 * 1024 * 1024;

/// How many ids the helper remembers at all (pixels or the way to decode them again): as many as
/// Skarn may hold (`bounds` of `held_images`).
pub const MAX_ENTRIES: usize = 4096;

/// The side of the blurred cover (02 KR-11).
pub const BLUR_SIDE: u32 = 64;

/// The radius of each of [`blurred_cover`]'s three box passes, in its 64 px pixels: together
/// close to a Gaussian of σ ≈ 3.5 px, about a twentieth of the card once Skarn scales it up.
pub const BLUR_RADIUS: u32 = 3;

/// The number of box passes: three make the Gaussian's bell closely enough.
pub const BLUR_PASSES: u32 = 3;

// ---------------------------------------------------------------------------------------------
// Pixels
// ---------------------------------------------------------------------------------------------

/// Decoded pixels: premultiplied ARGB8888, bytes B, G, R, A, rows packed.
#[derive(Clone, PartialEq, Eq)]
pub struct Pixels {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl fmt::Debug for Pixels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pixels({}×{})", self.width, self.height)
    }
}

impl Pixels {
    /// Pixels from premultiplied B, G, R, A bytes, `width * height * 4` of them.
    pub fn from_premultiplied_bgra(width: u32, height: u32, data: Vec<u8>) -> Option<Pixels> {
        let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        (width > 0 && height > 0 && data.len() == len).then_some(Pixels { width, height, data })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Bytes per row: rows are packed.
    pub fn stride(&self) -> u32 {
        self.width * 4
    }

    /// The rows, B, G, R, A.
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// The content id (01 §5.6): SHA-256 over [`FORMAT`], the width and height (little-endian) and
    /// the packed rows, cut to 16 bytes.
    pub fn id(&self) -> ImageId {
        let mut hash = Sha256::new();
        hash.update(FORMAT);
        hash.update(self.width.to_le_bytes());
        hash.update(self.height.to_le_bytes());
        hash.update(&self.data);
        let digest = hash.finalize();
        let mut id = [0; 16];
        id.copy_from_slice(&digest[..16]);
        ImageId(id)
    }

    /// The definition sent with the memfd.
    pub fn def(&self, usage: ImageUse) -> ImageDef {
        ImageDef {
            id: self.id(),
            usage,
            width: self.width,
            height: self.height,
            stride: self.stride(),
        }
    }

    /// These pixels scaled as `fit` says.
    pub fn scaled(&self, fit: Fit) -> Pixels {
        let (width, height) = fit.target(self.width, self.height);
        resize(self, width, height, fit.crops())
    }
}

/// Writes `bytes` into a new memfd and seals it (01 §5.6): Skarn checks for all four seals, and a
/// memfd that cannot shrink cannot make its mapping fault.
pub fn seal(bytes: &[u8]) -> io::Result<OwnedFd> {
    let fd = rustix::fs::memfd_create("skarn-image", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)?;
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    let fd = OwnedFd::from(file);
    rustix::fs::fcntl_add_seals(
        &fd,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(fd)
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// What a decode may cost. The decoders check the size in the header before they allocate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most encoded bytes read.
    pub input: usize,
    /// The largest width or height of the picture as stored (before scaling).
    pub side: u32,
    /// The most bytes the decoder may allocate, the decoded picture included.
    pub alloc: u64,
}

impl Limits {
    /// Icons: tray pixmaps, `IconThemePath` files, notification icons and `image-data` (whose
    /// sides the specification's senders keep far below 4096).
    pub const ICON: Limits = Limits {
        input: 4 * 1024 * 1024,
        side: 4096,
        alloc: 64 * 1024 * 1024,
    };

    /// Pictures: covers, notification images, clipboard images (≤ 32 MiB, 01 §7.3.9).
    pub const PICTURE: Limits = Limits {
        input: 32 * 1024 * 1024,
        side: 16384,
        alloc: 256 * 1024 * 1024,
    };

    /// Wallpapers (01 §7.3.10: 16384 px, 512 MiB).
    pub const WALLPAPER: Limits = Limits {
        input: 256 * 1024 * 1024,
        side: 16384,
        alloc: 512 * 1024 * 1024,
    };
}

/// How a picture is brought to the size Skarn asked for. Every result is at least 1 × 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Scaled down to fit inside the box, keeping its shape; never up (a raster icon smaller than
    /// the box stays sharp, and Skarn centres it). An SVG is drawn at the box's size.
    Within { width: u32, height: u32 },
    /// Scaled up or down to fit inside the box, keeping its shape (a wallpaper's `contain`, a small
    /// tray pixmap).
    Contain { width: u32, height: u32 },
    /// Scaled to cover the box, keeping its shape, the overflow cut off evenly (`cover`).
    Cover { width: u32, height: u32 },
    /// Scaled to the box's shape (`stretch`).
    Stretch { width: u32, height: u32 },
}

impl Fit {
    /// A square box, [`Fit::Within`]: icons at the size Skarn asked for.
    pub fn square(side: u32) -> Fit {
        Fit::Within {
            width: side,
            height: side,
        }
    }

    fn size(self) -> (u32, u32) {
        match self {
            Fit::Within { width, height }
            | Fit::Contain { width, height }
            | Fit::Cover { width, height }
            | Fit::Stretch { width, height } => (width.max(1), height.max(1)),
        }
    }

    fn with_size(self, width: u32, height: u32) -> Fit {
        match self {
            Fit::Within { .. } => Fit::Within { width, height },
            Fit::Contain { .. } => Fit::Contain { width, height },
            Fit::Cover { .. } => Fit::Cover { width, height },
            Fit::Stretch { .. } => Fit::Stretch { width, height },
        }
    }

    /// The same fit in a box no side of which exceeds `side`, shrunk evenly: what an image of a
    /// use may be at most (01 §5.6's table), whatever size was asked for.
    pub fn clamped(self, side: u32) -> Fit {
        let (width, height) = self.size();
        let side = side.max(1);
        if width <= side && height <= side {
            return self.with_size(width, height);
        }
        let scale = f64::from(side) / f64::from(width.max(height));
        let shrink = |v: u32| ((f64::from(v) * scale).round() as u32).clamp(1, side);
        self.with_size(shrink(width), shrink(height))
    }

    /// The size a `width × height` picture comes out at.
    pub fn target(self, width: u32, height: u32) -> (u32, u32) {
        let (bw, bh) = self.size();
        let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
        let keep = |scale: f64| {
            let out = |v: f64| ((v * scale).round() as u32).max(1);
            (out(w).min(bw), out(h).min(bh))
        };
        match self {
            Fit::Within { .. } => keep((f64::from(bw) / w).min(f64::from(bh) / h).min(1.0)),
            Fit::Contain { .. } => keep((f64::from(bw) / w).min(f64::from(bh) / h)),
            Fit::Cover { .. } | Fit::Stretch { .. } => (bw, bh),
        }
    }

    /// Whether the picture is cut to the box's shape before scaling.
    fn crops(self) -> bool {
        matches!(self, Fit::Cover { .. })
    }
}

/// Something to decode.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    /// An encoded file: PNG, JPEG, WebP, BMP or SVG (plain or gzipped), told apart by content.
    Encoded(&'a [u8]),
    /// A StatusNotifierItem `IconPixmap` entry (`(iiay)`): ARGB32 in network byte order, straight
    /// alpha, rows packed.
    SniPixmap { width: i32, height: i32, argb: &'a [u8] },
    /// A notification's `image-data` hint (`(iiibiiay)`, spec §5.1): 8-bit RGB or RGBA with
    /// straight alpha, rows `rowstride` apart, the last one possibly unpadded.
    ImageData {
        width: i32,
        height: i32,
        rowstride: i32,
        has_alpha: bool,
        bits_per_sample: i32,
        channels: i32,
        data: &'a [u8],
    },
}

/// Why nothing was decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Over a limit: the input's bytes, a side, the allocation, or the use's size.
    TooLarge(&'static str),
    /// Not a format the helper decodes.
    Unsupported,
    /// Broken or inconsistent data.
    Malformed(String),
    /// The decoder could not run, or panicked.
    Failed(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::TooLarge(what) => write!(f, "too large: {what}"),
            DecodeError::Unsupported => f.write_str("not a supported image format"),
            DecodeError::Malformed(why) => write!(f, "malformed image: {why}"),
            DecodeError::Failed(why) => write!(f, "decoding failed: {why}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes `input` and scales it as `fit` says. Blocking: run it through [`Images::run`].
pub fn decode(input: Input<'_>, fit: Fit, limits: &Limits) -> Result<Pixels, DecodeError> {
    let pixels = match input {
        Input::Encoded(bytes) => {
            if bytes.len() > limits.input {
                return Err(DecodeError::TooLarge("input bytes"));
            }
            match raster_format(bytes) {
                Some(format) => raster(bytes, format, limits)?,
                None if looks_like_svg(bytes) => return svg(bytes, fit, limits),
                None => return Err(DecodeError::Unsupported),
            }
        }
        Input::SniPixmap { width, height, argb } => sni_pixmap(width, height, argb, limits)?,
        Input::ImageData {
            width,
            height,
            rowstride,
            has_alpha,
            bits_per_sample,
            channels,
            data,
        } => image_data(
            width,
            height,
            rowstride,
            has_alpha,
            bits_per_sample,
            channels,
            data,
            limits,
        )?,
    };
    Ok(pixels.scaled(fit))
}

/// Decodes `input` for `usage`: the box clamped to what Skarn accepts for it.
pub fn decode_for(input: Input<'_>, usage: ImageUse, fit: Fit, limits: &Limits) -> Result<Pixels, DecodeError> {
    decode(input, fit.clamped(usage.limit().0), limits)
}

/// The raster formats the helper decodes, by their magic bytes.
fn raster_format(bytes: &[u8]) -> Option<ImageFormat> {
    match image::guess_format(bytes).ok()? {
        format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Bmp) => Some(format),
        _ => None,
    }
}

/// Whether `bytes` could be an SVG: gzip (SVGZ), or text starting with `<` after an optional BOM
/// and white space. usvg decides the rest.
fn looks_like_svg(bytes: &[u8]) -> bool {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return true;
    }
    let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    text.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'<')
}

fn raster(bytes: &[u8], format: ImageFormat, limits: &Limits) -> Result<Pixels, DecodeError> {
    let malformed = |err: image::ImageError| match err {
        image::ImageError::Limits(_) => DecodeError::TooLarge("decoder limits"),
        image::ImageError::Unsupported(_) => DecodeError::Unsupported,
        other => DecodeError::Malformed(other.to_string()),
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut image_limits = image::Limits::default();
    image_limits.max_image_width = Some(limits.side);
    image_limits.max_image_height = Some(limits.side);
    image_limits.max_alloc = Some(limits.alloc);
    reader.limits(image_limits);
    let mut decoder = reader.into_decoder().map_err(malformed)?;
    let (width, height) = decoder.dimensions();
    check_size(width, height, limits)?;
    // A broken EXIF block is not worth losing the picture over: it is shown unrotated.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(malformed)?;
    image.apply_orientation(orientation);
    let rgba = match image {
        DynamicImage::ImageRgba8(rgba) => rgba,
        other => other.to_rgba8(),
    };
    let (width, height) = rgba.dimensions();
    Ok(from_straight(width, height, rgba.into_raw(), [0, 1, 2, 3]))
}

/// Refuses a picture whose sides or 4-byte pixels exceed `limits`.
fn check_size(width: u32, height: u32, limits: &Limits) -> Result<(), DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::Malformed("an empty picture".into()));
    }
    if width > limits.side || height > limits.side {
        return Err(DecodeError::TooLarge("side"));
    }
    if u64::from(width) * u64::from(height) * 4 > limits.alloc {
        return Err(DecodeError::TooLarge("pixels"));
    }
    Ok(())
}

/// Premultiplies straight-alpha 4-byte pixels in place and reorders them to B, G, R, A. `order`
/// gives where R, G, B and A are in each input pixel.
fn from_straight(width: u32, height: u32, mut data: Vec<u8>, [r, g, b, a]: [usize; 4]) -> Pixels {
    for px in data.chunks_exact_mut(4) {
        let alpha = px[a];
        let (red, green, blue) = (px[r], px[g], px[b]);
        px[0] = premultiply(blue, alpha);
        px[1] = premultiply(green, alpha);
        px[2] = premultiply(red, alpha);
        px[3] = alpha;
    }
    Pixels { width, height, data }
}

/// `value * alpha / 255`, rounded.
fn premultiply(value: u8, alpha: u8) -> u8 {
    let product = u32::from(value) * u32::from(alpha) + 128;
    ((product + (product >> 8)) >> 8) as u8
}

fn sni_pixmap(width: i32, height: i32, argb: &[u8], limits: &Limits) -> Result<Pixels, DecodeError> {
    let (width, height) = sides(width, height, limits)?;
    if argb.len() as u64 != u64::from(width) * u64::from(height) * 4 {
        return Err(DecodeError::Malformed(
            "the pixmap's length is not width × height × 4".into(),
        ));
    }
    Ok(from_straight(width, height, argb.to_vec(), [1, 2, 3, 0]))
}

/// Two D-Bus `i32` sides as pixels within `limits`.
fn sides(width: i32, height: i32, limits: &Limits) -> Result<(u32, u32), DecodeError> {
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err(DecodeError::Malformed("a negative side".into()));
    };
    check_size(width, height, limits)?;
    Ok((width, height))
}

#[allow(clippy::too_many_arguments)]
fn image_data(
    width: i32,
    height: i32,
    rowstride: i32,
    has_alpha: bool,
    bits_per_sample: i32,
    channels: i32,
    data: &[u8],
    limits: &Limits,
) -> Result<Pixels, DecodeError> {
    let (width, height) = sides(width, height, limits)?;
    if bits_per_sample != 8 {
        return Err(DecodeError::Unsupported);
    }
    let channels: usize = match (channels, has_alpha) {
        (3, false) => 3,
        (4, true) => 4,
        _ => return Err(DecodeError::Malformed("channels and has_alpha disagree".into())),
    };
    let row = width as usize * channels;
    let Ok(rowstride) = usize::try_from(rowstride) else {
        return Err(DecodeError::Malformed("a negative rowstride".into()));
    };
    if rowstride < row {
        return Err(DecodeError::Malformed("the rowstride is shorter than a row".into()));
    }
    // GdkPixbuf's senders leave the last row unpadded; anything between that and full rows is
    // accepted, anything else is inconsistent.
    let least = rowstride as u64 * u64::from(height - 1) + row as u64;
    if (data.len() as u64) < least || data.len() as u64 > rowstride as u64 * u64::from(height) {
        return Err(DecodeError::Malformed(
            "the data's length does not match the rows".into(),
        ));
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height as usize {
        let line = &data[y * rowstride..y * rowstride + row];
        for px in line.chunks_exact(channels) {
            rgba.extend_from_slice(&px[..3]);
            rgba.push(if channels == 4 { px[3] } else { 255 });
        }
    }
    Ok(from_straight(width, height, rgba, [0, 1, 2, 3]))
}

/// Draws an SVG straight at the box's size (a vector picture has no size of its own to keep to).
fn svg(bytes: &[u8], fit: Fit, limits: &Limits) -> Result<Pixels, DecodeError> {
    let options = usvg::Options {
        // Nothing outside the file: no relative paths, no `file:`, no nested pictures in `data:`
        // URLs (the one decoder here should be `image`'s, under its limits).
        resources_dir: None,
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(bytes, &options).map_err(|err| DecodeError::Malformed(err.to_string()))?;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    // An SVG is sharp at any size: `Within` draws it at the box, as `Contain` does.
    let fit = match fit {
        Fit::Within { width, height } => Fit::Contain { width, height },
        other => other,
    };
    let (width, height) = fit.target(sw.ceil().max(1.0) as u32, sh.ceil().max(1.0) as u32);
    check_size(width, height, limits)?;
    let mut pixmap = tiny_skia::Pixmap::new(width, height).ok_or(DecodeError::TooLarge("side"))?;
    let (fx, fy) = (width as f32 / sw, height as f32 / sh);
    let transform = match fit {
        Fit::Cover { .. } => {
            let scale = fx.max(fy);
            tiny_skia::Transform::from_scale(scale, scale)
                .post_translate((width as f32 - sw * scale) / 2.0, (height as f32 - sh * scale) / 2.0)
        }
        Fit::Stretch { .. } => tiny_skia::Transform::from_scale(fx, fy),
        _ => {
            let scale = fx.min(fy);
            tiny_skia::Transform::from_scale(scale, scale)
        }
    };
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    // tiny-skia's pixels are premultiplied R, G, B, A.
    let mut data = pixmap.take();
    for px in data.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(Pixels { width, height, data })
}

// ---------------------------------------------------------------------------------------------
// Scaling and blurring
// ---------------------------------------------------------------------------------------------

/// Scales premultiplied pixels to `width × height`, cut to that shape first when `crop`.
fn resize(src: &Pixels, width: u32, height: u32, crop: bool) -> Pixels {
    if (width, height) == (src.width, src.height) {
        return src.clone();
    }
    let Ok(source) = ImageRef::new(src.width, src.height, &src.data, PixelType::U8x4) else {
        unreachable!("Pixels hold width × height 4-byte pixels");
    };
    let mut out = ResizeImage::new(width, height, PixelType::U8x4);
    // The pixels are premultiplied already: the resizer must not multiply them again.
    let mut options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(false);
    if crop {
        options = options.fit_into_destination(Some((0.5, 0.5)));
    }
    if let Err(err) = Resizer::new().resize(&source, &mut out, &options) {
        unreachable!("both images are U8x4: {err}");
    }
    let mut data = out.into_vec();
    // Lanczos rings: a colour may overshoot its alpha, which premultiplied pixels cannot hold.
    for px in data.chunks_exact_mut(4) {
        let alpha = px[3];
        for channel in &mut px[..3] {
            *channel = (*channel).min(alpha);
        }
    }
    Pixels { width, height, data }
}

/// The blurred copy of a cover (02 KR-11): at most [`BLUR_SIDE`] px a side, blurred by
/// [`BLUR_PASSES`] box passes of [`BLUR_RADIUS`].
pub fn blurred_cover(cover: &Pixels) -> Pixels {
    let mut small = cover.scaled(Fit::Within {
        width: BLUR_SIDE,
        height: BLUR_SIDE,
    });
    box_blur(&mut small, BLUR_RADIUS, BLUR_PASSES);
    small
}

/// Blurs premultiplied pixels in place with `passes` box blurs of `radius`, horizontal then
/// vertical, the edges extended. Premultiplied pixels average correctly, transparent ones included.
pub fn box_blur(pixels: &mut Pixels, radius: u32, passes: u32) {
    if radius == 0 || passes == 0 {
        return;
    }
    let (width, height) = (pixels.width as usize, pixels.height as usize);
    let mut line = Vec::new();
    for _ in 0..passes {
        for y in 0..height {
            blur_line(&mut pixels.data, y * width * 4, 4, width, radius as usize, &mut line);
        }
        for x in 0..width {
            blur_line(&mut pixels.data, x * 4, width * 4, height, radius as usize, &mut line);
        }
    }
}

/// One box pass over `len` pixels starting at byte `start`, `step` bytes apart: a running sum over
/// `2 * radius + 1` pixels, clamped at both ends.
fn blur_line(data: &mut [u8], start: usize, step: usize, len: usize, radius: usize, line: &mut Vec<[u8; 4]>) {
    line.clear();
    line.extend((0..len).map(|i| {
        let at = start + i * step;
        [data[at], data[at + 1], data[at + 2], data[at + 3]]
    }));
    let at = |i: isize| line[i.clamp(0, len as isize - 1) as usize];
    let window = (2 * radius + 1) as u32;
    let mut sum = [0u32; 4];
    for i in -(radius as isize)..=radius as isize {
        let px = at(i);
        for c in 0..4 {
            sum[c] += u32::from(px[c]);
        }
    }
    for i in 0..len {
        let out = start + i * step;
        for c in 0..4 {
            data[out + c] = ((sum[c] + window / 2) / window) as u8;
        }
        let (enter, leave) = (at((i + radius + 1) as isize), at(i as isize - radius as isize));
        for c in 0..4 {
            sum[c] = sum[c] + u32::from(enter[c]) - u32::from(leave[c]);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The helper's side of the store
// ---------------------------------------------------------------------------------------------

/// How to decode an image again once its pixels left the cache: its file, read and decoded as the
/// first time. Called on the blocking pool.
pub type Origin = Arc<dyn Fn() -> Result<Pixels, DecodeError> + Send + Sync>;

/// What the services send images through: it knows which ids Skarn holds, keeps recent pixels,
/// and answers `ImageWanted` (01 §5.6). Cloning it is cheap.
#[derive(Clone)]
pub struct Images {
    inner: Arc<Inner>,
}

struct Inner {
    publish: Publisher,
    decoders: Semaphore,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What Skarn holds, or is about to: sent, not released.
    held: HashSet<ImageId>,
    entries: HashMap<ImageId, Entry>,
    /// Bytes of the pixels in `entries`.
    bytes: usize,
    /// A counter for the LRU order.
    tick: u64,
}

struct Entry {
    usage: ImageUse,
    pixels: Option<Arc<Pixels>>,
    origin: Option<Origin>,
    used: u64,
}

impl fmt::Debug for Images {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("Images")
            .field("held", &state.held.len())
            .field("entries", &state.entries.len())
            .field("bytes", &state.bytes)
            .finish()
    }
}

impl Images {
    /// The store, knowing the ids Skarn kept from a previous helper (`SkarnHello.held_images`).
    pub fn new(publish: Publisher, held: &[ImageId]) -> Images {
        Images {
            inner: Arc::new(Inner {
                publish,
                decoders: Semaphore::new(DECODERS),
                state: Mutex::new(State {
                    held: held.iter().copied().collect(),
                    ..State::default()
                }),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Every change is complete before the lock is released; a panic elsewhere leaves nothing
        // half-done.
        self.inner.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs a decode on the blocking pool, at most [`DECODERS`] at once. A decoder that panics is
    /// a failed decode, not a dead service.
    pub async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T, DecodeError> + Send + 'static,
    ) -> Result<T, DecodeError> {
        let _permit = self
            .inner
            .decoders
            .acquire()
            .await
            .map_err(|_| DecodeError::Failed("the decoders are closed".into()))?;
        match tokio::task::spawn_blocking(job).await {
            Ok(result) => result,
            Err(err) if err.is_panic() => Err(DecodeError::Failed("the decoder panicked".into())),
            Err(_) => Err(DecodeError::Failed("the runtime is ending".into())),
        }
    }

    /// Makes `pixels` available to Skarn as `usage` and returns their id for the objects that
    /// refer to them. The `Image` goes out in the next batch, before those objects, unless Skarn
    /// holds the id already. `origin`, if given, decodes them again after they left the cache.
    pub async fn send(&self, usage: ImageUse, pixels: Pixels, origin: Option<Origin>) -> Result<ImageId, DecodeError> {
        let def = pixels.def(usage);
        if def.validate().is_err() {
            return Err(DecodeError::TooLarge("the image's use"));
        }
        let pixels = Arc::new(pixels);
        let fresh = {
            let mut state = self.lock();
            state.remember(def.id, usage, &pixels, origin);
            state.held.insert(def.id)
        };
        let id = def.id;
        if fresh {
            self.transmit(def, pixels).await;
        }
        Ok(id)
    }

    /// Seals `pixels` (on the blocking pool: a wallpaper is up to 256 MiB) and hands them to the
    /// publisher. On failure Skarn does not hold the id, and draws a placeholder until it asks.
    async fn transmit(&self, def: ImageDef, pixels: Arc<Pixels>) {
        let sealed = tokio::task::spawn_blocking(move || seal(pixels.bytes())).await;
        match sealed {
            Ok(Ok(fd)) => self.inner.publish.image(def, fd),
            Ok(Err(err)) => {
                tracing::warn!("cannot pass an image to Skarn: {err}");
                self.lock().held.remove(&def.id);
            }
            Err(_) => {
                self.lock().held.remove(&def.id);
            }
        }
    }

    /// Whether Skarn holds `id` as far as the helper knows.
    pub fn holds(&self, id: ImageId) -> bool {
        self.lock().held.contains(&id)
    }

    /// Answers Skarn's image notices until the link ends.
    pub async fn serve(self, mut notices: mpsc::UnboundedReceiver<ImageNotice>) {
        while let Some(notice) = notices.recv().await {
            self.notice(notice).await;
        }
    }

    /// `ImageRelease`: Skarn dropped the ids (the pixels stay cached, it may want them again).
    /// `ImageWanted`: each id is sent again from the cache or its origin, or answered `ImageGone`.
    pub async fn notice(&self, notice: ImageNotice) {
        match notice {
            ImageNotice::Released(ids) => {
                let mut state = self.lock();
                for id in ids {
                    state.held.remove(&id);
                }
            }
            ImageNotice::Wanted(ids) => {
                for id in ids {
                    self.want(id).await;
                }
            }
        }
    }

    async fn want(&self, id: ImageId) {
        let (usage, pixels, origin) = {
            let mut state = self.lock();
            // Skarn asks because it does not have the image, whatever the helper thought.
            state.held.remove(&id);
            state.tick += 1;
            let tick = state.tick;
            match state.entries.get_mut(&id) {
                Some(entry) => {
                    entry.used = tick;
                    (entry.usage, entry.pixels.clone(), entry.origin.clone())
                }
                None => {
                    drop(state);
                    self.inner.publish.image_gone(id);
                    return;
                }
            }
        };
        let pixels = match (pixels, origin) {
            (Some(pixels), _) => Ok((*pixels).clone()),
            (None, Some(origin)) => self.run(move || origin()).await,
            (None, None) => Err(DecodeError::Failed("neither cached nor decodable again".into())),
        };
        match pixels {
            // The source changed since: the object that referred to `id` gets a new id with its
            // next update, and this one is gone.
            Ok(pixels) if pixels.id() == id => {
                let _ = self.send(usage, pixels, None).await;
            }
            Ok(_) => self.inner.publish.image_gone(id),
            Err(err) => {
                tracing::debug!("cannot produce {id:?} again: {err}");
                self.inner.publish.image_gone(id);
            }
        }
    }
}

impl State {
    /// Records `pixels` (and their origin), marks them used and trims the cache.
    fn remember(&mut self, id: ImageId, usage: ImageUse, pixels: &Arc<Pixels>, origin: Option<Origin>) {
        self.tick += 1;
        let used = self.tick;
        let keep = pixels.bytes().len() <= CACHE_ENTRY_MAX;
        let entry = self.entries.entry(id).or_insert(Entry {
            usage,
            pixels: None,
            origin: None,
            used,
        });
        entry.used = used;
        entry.usage = usage;
        if origin.is_some() {
            entry.origin = origin;
        }
        if keep && entry.pixels.is_none() {
            entry.pixels = Some(pixels.clone());
            self.bytes += pixels.bytes().len();
        }
        self.trim(id);
    }

    /// Drops the least recently used pixels over [`CACHE_BUDGET`], then the least recently used
    /// entries over [`MAX_ENTRIES`] and those left with nothing to offer. `keep` was just used.
    fn trim(&mut self, keep: ImageId) {
        while self.bytes > CACHE_BUDGET {
            let oldest = self
                .entries
                .iter()
                .filter(|(id, entry)| **id != keep && entry.pixels.is_some())
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id);
            let Some(id) = oldest else { break };
            let entry = self.entries.get_mut(&id).expect("just found");
            let pixels = entry.pixels.take().expect("just checked");
            self.bytes -= pixels.bytes().len();
            if entry.origin.is_none() {
                self.entries.remove(&id);
            }
        }
        while self.entries.len() > MAX_ENTRIES {
            let oldest = self
                .entries
                .iter()
                .filter(|(id, _)| **id != keep)
                .min_by_key(|(_, entry)| entry.used)
                .map(|(id, _)| *id);
            let Some(id) = oldest else { break };
            if let Some(Entry {
                pixels: Some(pixels), ..
            }) = self.entries.remove(&id)
            {
                self.bytes -= pixels.bytes().len();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fuzzing
// ---------------------------------------------------------------------------------------------

/// The bodies of the fuzz targets (`panel-helper/fuzz`), which the tests also run over mutated
/// fixtures on machines without `cargo fuzz`.
pub mod fuzzing {
    use super::{Fit, Input, Limits};

    /// Limits small enough for a fuzzer to stay fast, large enough for every branch.
    const LIMITS: Limits = Limits {
        input: 1024 * 1024,
        side: 1024,
        alloc: 16 * 1024 * 1024,
    };

    /// Decodes whatever `data` holds and returns the pixels' byte count, or 0. The first byte picks
    /// the input kind and the fit; for a pixmap and `image-data` the next bytes are the header's
    /// fields. Never panics.
    pub fn decode(data: &[u8]) -> usize {
        let Some((&head, rest)) = data.split_first() else {
            return 0;
        };
        let side = 1 + u32::from(head >> 4) * 8;
        let fit = match (head >> 2) & 3 {
            0 => Fit::square(side),
            1 => Fit::Contain {
                width: side,
                height: side / 2 + 1,
            },
            2 => Fit::Cover {
                width: side / 2 + 1,
                height: side,
            },
            _ => Fit::Stretch {
                width: side,
                height: side,
            },
        };
        let field = |bytes: &[u8], at: usize| {
            bytes
                .get(at..at + 2)
                .map_or(0, |b| i32::from(i16::from_le_bytes([b[0], b[1]])))
        };
        let input = match head & 3 {
            0 | 1 => Input::Encoded(rest),
            2 => Input::SniPixmap {
                width: field(rest, 0),
                height: field(rest, 2),
                argb: rest.get(4..).unwrap_or_default(),
            },
            _ => Input::ImageData {
                width: field(rest, 0),
                height: field(rest, 2),
                rowstride: field(rest, 4),
                has_alpha: field(rest, 6) & 1 == 1,
                bits_per_sample: field(rest, 8),
                channels: field(rest, 10),
                data: rest.get(12..).unwrap_or_default(),
            },
        };
        super::decode(input, fit, &LIMITS).map_or(0, |pixels| pixels.bytes().len())
    }
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use image::{ImageEncoder, RgbaImage};
    use skarn_panel_proto::async_link::Outgoing;
    use skarn_panel_proto::panel::ToSkarn;

    use super::*;

    /// A 4 × 2 picture: the left half opaque red, the right half half-transparent blue.
    fn halves() -> RgbaImage {
        RgbaImage::from_fn(4, 2, |x, _| {
            if x < 2 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 128])
            }
        })
    }

    fn encode(image: &RgbaImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Vec::new();
        let (w, h) = image.dimensions();
        match format {
            ImageFormat::Png => image::codecs::png::PngEncoder::new(&mut out)
                .write_image(image, w, h, image::ExtendedColorType::Rgba8)
                .unwrap(),
            ImageFormat::WebP => image::codecs::webp::WebPEncoder::new_lossless(&mut out)
                .write_image(image, w, h, image::ExtendedColorType::Rgba8)
                .unwrap(),
            ImageFormat::Bmp => image::codecs::bmp::BmpEncoder::new(&mut out)
                .write_image(image, w, h, image::ExtendedColorType::Rgba8)
                .unwrap(),
            ImageFormat::Jpeg => {
                let rgb = DynamicImage::ImageRgba8(image.clone()).to_rgb8();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 100)
                    .write_image(&rgb, w, h, image::ExtendedColorType::Rgb8)
                    .unwrap()
            }
            _ => unreachable!(),
        }
        out
    }

    /// The pixel at `(x, y)` as B, G, R, A.
    fn at(pixels: &Pixels, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * pixels.width + x) * 4) as usize;
        pixels.data[i..i + 4].try_into().unwrap()
    }

    fn close(a: [u8; 4], b: [u8; 4], tolerance: u8) -> bool {
        a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= tolerance)
    }

    fn natural() -> Fit {
        Fit::square(4096)
    }

    const RED: [u8; 4] = [0, 0, 255, 255];
    /// Blue at alpha 128, premultiplied: 255 * 128 / 255.
    const HALF_BLUE: [u8; 4] = [128, 0, 0, 128];

    #[test]
    fn png_webp_and_bmp_decode_to_premultiplied_bgra() {
        for format in [ImageFormat::Png, ImageFormat::WebP, ImageFormat::Bmp] {
            let pixels = decode(Input::Encoded(&encode(&halves(), format)), natural(), &Limits::ICON).unwrap();
            assert_eq!(
                (pixels.width(), pixels.height(), pixels.stride()),
                (4, 2, 16),
                "{format:?}"
            );
            assert_eq!(at(&pixels, 0, 0), RED, "{format:?}");
            assert_eq!(at(&pixels, 3, 1), HALF_BLUE, "{format:?}");
        }
    }

    /// Inserts an APP1 EXIF segment holding only `Orientation = value` after a JPEG's SOI.
    fn with_orientation(jpeg: &[u8], value: u16) -> Vec<u8> {
        let mut tiff = b"II*\0".to_vec();
        tiff.extend(8u32.to_le_bytes()); // the first IFD
        tiff.extend(1u16.to_le_bytes()); // one entry
        tiff.extend(0x0112u16.to_le_bytes()); // Orientation
        tiff.extend(3u16.to_le_bytes()); // SHORT
        tiff.extend(1u32.to_le_bytes()); // one value
        tiff.extend(value.to_le_bytes());
        tiff.extend([0, 0]);
        tiff.extend(0u32.to_le_bytes()); // no next IFD
        let mut app1 = b"Exif\0\0".to_vec();
        app1.extend(tiff);
        let mut out = jpeg[..2].to_vec();
        out.extend([0xff, 0xe1]);
        out.extend(((app1.len() + 2) as u16).to_be_bytes());
        out.extend(app1);
        out.extend(&jpeg[2..]);
        out
    }

    #[test]
    fn jpeg_is_turned_upright_by_its_exif_orientation() {
        let red_left = RgbaImage::from_fn(16, 8, |x, _| {
            if x < 8 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 255])
            }
        });
        let plain = encode(&red_left, ImageFormat::Jpeg);
        let upright = decode(Input::Encoded(&plain), natural(), &Limits::ICON).unwrap();
        assert_eq!((upright.width(), upright.height()), (16, 8));
        assert!(close(at(&upright, 2, 4), RED, 8), "{:?}", at(&upright, 2, 4));

        // 6: the stored picture is to be turned 90° clockwise, so its left half ends up on top.
        let turned = decode(Input::Encoded(&with_orientation(&plain, 6)), natural(), &Limits::ICON).unwrap();
        assert_eq!((turned.width(), turned.height()), (8, 16));
        assert!(close(at(&turned, 4, 2), RED, 8), "{:?}", at(&turned, 4, 2));
        assert!(
            close(at(&turned, 4, 13), [255, 0, 0, 255], 8),
            "{:?}",
            at(&turned, 4, 13)
        );
    }

    #[test]
    fn svg_is_drawn_at_the_asked_size_and_reads_no_files() {
        let svg = br##"<?xml version="1.0"?>
            <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"
                 width="16" height="8">
              <rect x="0" y="0" width="8" height="8" fill="#ff0000"/>
              <rect x="8" y="0" width="8" height="8" fill="#0000ff" fill-opacity="0.5"/>
              <image x="0" y="0" width="16" height="8" xlink:href="/etc/passwd"/>
              <image x="0" y="0" width="16" height="8" xlink:href="file:///etc/hostname"/>
            </svg>"##;
        let pixels = decode(Input::Encoded(svg), Fit::square(32), &Limits::ICON).unwrap();
        assert_eq!(
            (pixels.width(), pixels.height()),
            (32, 16),
            "Within draws an SVG at the box"
        );
        assert_eq!(at(&pixels, 4, 8), RED);
        assert!(close(at(&pixels, 28, 8), HALF_BLUE, 1), "{:?}", at(&pixels, 28, 8));

        let cover = decode(Input::Encoded(svg), Fit::Cover { width: 8, height: 8 }, &Limits::ICON).unwrap();
        assert_eq!((cover.width(), cover.height()), (8, 8));
        assert_eq!(at(&cover, 0, 4), RED, "the middle half is kept");

        assert!(matches!(
            decode(Input::Encoded(b"<svg"), Fit::square(8), &Limits::ICON),
            Err(DecodeError::Malformed(_))
        ));
    }

    #[test]
    fn sni_pixmaps_are_argb32_in_network_order() {
        // Two pixels: opaque red, then blue at alpha 128.
        let argb = [255, 255, 0, 0, 128, 0, 0, 255];
        let pixels = decode(
            Input::SniPixmap {
                width: 2,
                height: 1,
                argb: &argb,
            },
            natural(),
            &Limits::ICON,
        )
        .unwrap();
        assert_eq!(pixels.bytes(), [RED, HALF_BLUE].concat());

        for (width, height, len) in [(2, 2, 8), (-2, 1, 8), (0, 1, 0), (5000, 1, 20000)] {
            assert!(
                decode(
                    Input::SniPixmap {
                        width,
                        height,
                        argb: &vec![0; len]
                    },
                    natural(),
                    &Limits::ICON
                )
                .is_err(),
                "{width}×{height} with {len} bytes"
            );
        }
    }

    fn image_data(width: i32, height: i32, rowstride: i32, channels: i32, data: &[u8]) -> Input<'_> {
        Input::ImageData {
            width,
            height,
            rowstride,
            has_alpha: channels == 4,
            bits_per_sample: 8,
            channels,
            data,
        }
    }

    #[test]
    fn notification_image_data_with_three_and_four_channels() {
        // 2 × 2 RGB, rows padded to 8 bytes, the last one unpadded.
        let rgb = [255, 0, 0, 0, 0, 255, 9, 9, 0, 255, 0, 255, 255, 255];
        let pixels = decode(image_data(2, 2, 8, 3, &rgb), natural(), &Limits::ICON).unwrap();
        assert_eq!(at(&pixels, 0, 0), RED);
        assert_eq!(at(&pixels, 1, 0), [255, 0, 0, 255]);
        assert_eq!(at(&pixels, 0, 1), [0, 255, 0, 255]);
        assert_eq!(at(&pixels, 1, 1), [255, 255, 255, 255]);
        // The same with the last row padded too.
        let mut padded = rgb.to_vec();
        padded.extend([0, 0]);
        assert_eq!(
            decode(image_data(2, 2, 8, 3, &padded), natural(), &Limits::ICON).unwrap(),
            pixels
        );

        let rgba = [255, 0, 0, 255, 0, 0, 255, 128];
        let pixels = decode(image_data(2, 1, 8, 4, &rgba), natural(), &Limits::ICON).unwrap();
        assert_eq!(pixels.bytes(), [RED, HALF_BLUE].concat());

        let refused = [
            image_data(2, 2, 5, 3, &rgb),       // a row longer than the rowstride
            image_data(2, 2, 8, 3, &rgb[..13]), // the last row short
            image_data(2, 2, 8, 3, &[0; 17]),   // more than the rows
            image_data(2, 1, -8, 4, &rgba),
            image_data(5000, 1, 20000, 4, &[0; 20000]),
            Input::ImageData {
                width: 2,
                height: 1,
                rowstride: 8,
                has_alpha: false,
                bits_per_sample: 8,
                channels: 4,
                data: &rgba,
            },
            Input::ImageData {
                width: 2,
                height: 1,
                rowstride: 16,
                has_alpha: true,
                bits_per_sample: 16,
                channels: 4,
                data: &[0; 16],
            },
        ];
        for input in refused {
            assert!(decode(input, natural(), &Limits::ICON).is_err(), "{input:?}");
        }
    }

    /// The CRC of a PNG chunk.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// A valid PNG whose header claims `width × height`.
    fn png_claiming(width: u32, height: u32) -> Vec<u8> {
        let mut png = encode(&halves(), ImageFormat::Png);
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let crc = crc32(&png[12..29]);
        png[29..33].copy_from_slice(&crc.to_be_bytes());
        png
    }

    #[test]
    fn oversize_and_malformed_input_is_refused() {
        let png = encode(&halves(), ImageFormat::Png);
        assert!(decode(Input::Encoded(&png_claiming(4, 2)), natural(), &Limits::ICON).is_ok());
        assert_eq!(
            decode(
                Input::Encoded(&png_claiming(100_000, 100_000)),
                natural(),
                &Limits::PICTURE
            ),
            Err(DecodeError::TooLarge("decoder limits"))
        );
        let tiny = Limits {
            input: png.len() - 1,
            ..Limits::ICON
        };
        assert_eq!(
            decode(Input::Encoded(&png), natural(), &tiny),
            Err(DecodeError::TooLarge("input bytes"))
        );
        let narrow = Limits {
            side: 3,
            ..Limits::ICON
        };
        assert!(matches!(
            decode(Input::Encoded(&png), natural(), &narrow),
            Err(DecodeError::TooLarge(_))
        ));
        for bad in [&png[..png.len() / 2], &png[..8], b"", b"GIF89a....", b"\0\0\0\0"] {
            assert!(
                decode(Input::Encoded(bad), natural(), &Limits::ICON).is_err(),
                "{bad:?}"
            );
        }
        let jpeg = encode(&halves(), ImageFormat::Jpeg);
        assert!(decode(Input::Encoded(&jpeg[..jpeg.len() / 2]), natural(), &Limits::ICON).is_err());
    }

    /// A tiny xorshift, so the run is the same everywhere.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n.max(1) as u64) as usize
        }
    }

    #[test]
    fn random_and_mutated_input_never_panics() {
        let mut seeds: Vec<Vec<u8>> = [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Bmp]
            .into_iter()
            .map(|format| encode(&halves(), format))
            .collect();
        seeds.push(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4"/></svg>"#
                .to_vec(),
        );
        let mut rng = Rng(0x5eed_1a6e);
        for round in 0..3000 {
            let mut data = vec![(rng.next() & 0xff) as u8];
            if round % 5 == 0 {
                data.extend((0..rng.below(256)).map(|_| rng.next() as u8));
            } else {
                data.extend(&seeds[rng.below(seeds.len())]);
                for _ in 0..1 + rng.below(8) {
                    let len = data.len();
                    if len < 2 {
                        break;
                    }
                    match rng.below(3) {
                        0 => data[1 + rng.below(len - 1)] = rng.next() as u8,
                        1 => data.truncate(1 + rng.below(len - 1)),
                        _ => data.insert(1 + rng.below(len - 1), rng.next() as u8),
                    }
                }
            }
            fuzzing::decode(&data);
        }
    }

    #[test]
    fn equal_pixels_have_equal_ids() {
        let from_png = decode(
            Input::Encoded(&encode(&halves(), ImageFormat::Png)),
            natural(),
            &Limits::ICON,
        )
        .unwrap();
        let from_bmp = decode(
            Input::Encoded(&encode(&halves(), ImageFormat::Bmp)),
            natural(),
            &Limits::ICON,
        )
        .unwrap();
        assert_eq!(from_png, from_bmp);
        assert_eq!(from_png.id(), from_bmp.id(), "the id is the pixels', not the file's");

        let mut other = from_png.clone();
        other.data[0] ^= 1;
        assert_ne!(other.id(), from_png.id());
        let reshaped = Pixels::from_premultiplied_bgra(2, 4, from_png.data.clone()).unwrap();
        assert_ne!(reshaped.id(), from_png.id(), "the size is part of the id");
        assert_eq!(from_png.def(ImageUse::TrayIcon).id, from_png.id());
    }

    #[test]
    fn sealed_memfds_hold_the_pixels_and_cannot_change() {
        use std::io::{Read, Seek};

        let pixels = decode(
            Input::Encoded(&encode(&halves(), ImageFormat::Png)),
            natural(),
            &Limits::ICON,
        )
        .unwrap();
        let fd = seal(pixels.bytes()).unwrap();
        let seals = rustix::fs::fcntl_get_seals(&fd).unwrap();
        assert!(seals.contains(SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL));
        let stat = rustix::fs::fstat(&fd).unwrap();
        assert_eq!(stat.st_size as u64, u64::from(pixels.stride() * pixels.height()));

        let mut file = File::from(fd);
        assert!(file.write_all(b"x").is_err(), "writes are sealed");
        assert!(file.set_len(1).is_err(), "shrinking is sealed");
        let mut back = Vec::new();
        file.rewind().unwrap();
        file.read_to_end(&mut back).unwrap();
        assert_eq!(back, pixels.bytes());
    }

    #[test]
    fn fits_come_out_at_the_right_size() {
        assert_eq!(Fit::square(64).target(640, 320), (64, 32));
        assert_eq!(Fit::square(64).target(16, 8), (16, 8), "Within never scales up");
        let contain = Fit::Contain { width: 64, height: 64 };
        assert_eq!(contain.target(16, 8), (64, 32));
        assert_eq!(Fit::Cover { width: 100, height: 50 }.target(30, 70), (100, 50));
        assert_eq!(Fit::Stretch { width: 7, height: 3 }.target(1, 1000), (7, 3));
        assert_eq!(Fit::square(64).target(10_000, 1), (64, 1), "never below one pixel");
        assert_eq!(
            Fit::Cover {
                width: 10_000,
                height: 5_000
            }
            .clamped(ImageUse::Art.limit().0),
            Fit::Cover {
                width: 1024,
                height: 512
            }
        );
        assert_eq!(Fit::square(0).target(5, 5), (1, 1));
    }

    #[test]
    fn scaling_keeps_premultiplied_pixels_valid_and_crops_a_cover_evenly() {
        // Sharp opaque/transparent edges: a ringing filter would push colour above alpha.
        let checker = RgbaImage::from_fn(64, 64, |x, y| {
            if (x / 4 + y / 4) % 2 == 0 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([255, 0, 0, 0])
            }
        });
        let png = encode(&checker, ImageFormat::Png);
        for fit in [
            Fit::square(23),
            Fit::Contain { width: 150, height: 90 },
            Fit::Stretch { width: 17, height: 5 },
        ] {
            let pixels = decode(Input::Encoded(&png), fit, &Limits::ICON).unwrap();
            assert_eq!((pixels.width(), pixels.height()), fit.target(64, 64));
            for px in pixels.bytes().chunks_exact(4) {
                assert!(px[..3].iter().all(|c| *c <= px[3]), "{px:?} in {fit:?}");
            }
        }

        // 30 × 10: red, green, blue thirds. Covering a square keeps the green third only.
        let thirds = RgbaImage::from_fn(30, 10, |x, _| match x / 10 {
            0 => image::Rgba([255, 0, 0, 255]),
            1 => image::Rgba([0, 255, 0, 255]),
            _ => image::Rgba([0, 0, 255, 255]),
        });
        let png = encode(&thirds, ImageFormat::Png);
        let cover = decode(Input::Encoded(&png), Fit::Cover { width: 5, height: 5 }, &Limits::ICON).unwrap();
        assert_eq!((cover.width(), cover.height()), (5, 5));
        assert!(close(at(&cover, 2, 2), [0, 255, 0, 255], 2), "{:?}", at(&cover, 2, 2));
    }

    #[test]
    fn the_blurred_cover_is_small_soft_and_premultiplied() {
        let sharp = RgbaImage::from_fn(512, 256, |x, _| {
            if x < 256 {
                image::Rgba([255, 255, 255, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            }
        });
        let cover = decode(
            Input::Encoded(&encode(&sharp, ImageFormat::Png)),
            natural(),
            &Limits::PICTURE,
        )
        .unwrap();
        let blurred = blurred_cover(&cover);
        assert_eq!((blurred.width(), blurred.height()), (64, 32));
        assert_eq!(at(&blurred, 0, 16), [255; 4], "far from the edge it keeps its colour");
        assert_eq!(at(&blurred, 63, 16), [0; 4]);
        let edge = at(&blurred, 32, 16);
        assert!(edge[3] > 40 && edge[3] < 215, "the edge is soft: {edge:?}");
        for px in blurred.bytes().chunks_exact(4) {
            assert!(px[..3].iter().all(|c| *c <= px[3]), "{px:?}");
        }

        let mut flat = Pixels::from_premultiplied_bgra(5, 3, [10, 20, 30, 40].repeat(15)).unwrap();
        let before = flat.clone();
        box_blur(&mut flat, 4, 3);
        assert_eq!(flat, before, "a flat picture stays flat, edges included");
        let small = Pixels::from_premultiplied_bgra(8, 8, vec![255; 256]).unwrap();
        assert_eq!(blurred_cover(&small).width(), 8, "a small cover is not scaled up");
    }

    // The store --------------------------------------------------------------------------------

    /// Opaque `side × side` pixels that differ by `seed`.
    fn pixels(seed: u8, side: u32) -> Pixels {
        let len = (side * side * 4) as usize;
        let data = (0..len)
            .map(|i| if i % 4 == 3 { 255 } else { (i as u8).wrapping_add(seed) })
            .collect();
        Pixels::from_premultiplied_bgra(side, side, data).unwrap()
    }

    /// What the publisher sent, as `image <id>` and `gone <id>` lines, waiting up to a second for
    /// at least `least` of them.
    async fn sent(rx: &mut mpsc::Receiver<Outgoing<ToSkarn>>, least: usize) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let wait = if out.len() >= least {
                Duration::from_millis(60)
            } else {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            };
            match tokio::time::timeout(wait, rx.recv()).await {
                Ok(Some(Outgoing { msg, fds })) => match msg {
                    ToSkarn::Image(def) => out.push((format!("image {:?}", def.id), fds.len())),
                    ToSkarn::ImageGone { id } => out.push((format!("gone {id:?}"), fds.len())),
                    _ => {}
                },
                _ => return out,
            }
        }
    }

    #[tokio::test]
    async fn an_image_is_sent_once_and_again_only_when_wanted() {
        let (tx, mut rx) = mpsc::channel(64);
        let publisher = Publisher::start(tx);
        let held = pixels(9, 4);
        let images = Images::new(publisher, &[held.id()]);

        let icon = pixels(1, 16);
        let id = images.send(ImageUse::TrayIcon, icon.clone(), None).await.unwrap();
        assert_eq!(id, icon.id());
        assert_eq!(images.send(ImageUse::TrayIcon, icon.clone(), None).await.unwrap(), id);
        assert_eq!(
            images.send(ImageUse::TrayIcon, held.clone(), None).await.unwrap(),
            held.id()
        );
        assert_eq!(
            sent(&mut rx, 1).await,
            [(format!("image {id:?}"), 1)],
            "once, and nothing for what Skarn kept from the last helper"
        );

        images.notice(ImageNotice::Released(vec![id])).await;
        assert!(!images.holds(id));
        let unknown = ImageId([7; 16]);
        images.notice(ImageNotice::Wanted(vec![id, unknown])).await;
        assert_eq!(
            sent(&mut rx, 2).await,
            [(format!("image {id:?}"), 1), (format!("gone {unknown:?}"), 0)]
        );
        assert!(images.holds(id));

        let too_big = pixels(2, 300);
        assert_eq!(
            images.send(ImageUse::TrayIcon, too_big, None).await,
            Err(DecodeError::TooLarge("the image's use"))
        );
    }

    #[tokio::test]
    async fn evicted_pixels_are_decoded_again_from_their_origin() {
        let (tx, mut rx) = mpsc::channel(64);
        let images = Images::new(Publisher::start(tx), &[]);
        let side = 1024; // 4 MiB each: seventeen overflow the cache
        let first = pixels(0, side);
        let first_id = first.id();
        let copy = first.clone();
        let origin: Origin = Arc::new(move || Ok(copy.clone()));
        images.send(ImageUse::Art, first, Some(origin)).await.unwrap();
        let mut others = Vec::new();
        for seed in 1..=17 {
            others.push(images.send(ImageUse::Art, pixels(seed, side), None).await.unwrap());
        }
        {
            let state = images.lock();
            assert!(state.bytes <= CACHE_BUDGET);
            assert!(state.entries[&first_id].pixels.is_none(), "the oldest pixels left");
            assert!(
                !state.entries.contains_key(&others[0]),
                "without an origin it is forgotten"
            );
        }
        sent(&mut rx, 18).await;

        images
            .notice(ImageNotice::Wanted(vec![first_id, others[0], others[16]]))
            .await;
        assert_eq!(
            sent(&mut rx, 3).await,
            [
                (format!("image {first_id:?}"), 1),
                (format!("gone {:?}", others[0]), 0),
                (format!("image {:?}", others[16]), 1),
            ]
        );
    }

    #[tokio::test]
    async fn a_panicking_decoder_is_a_failed_decode() {
        let (tx, _rx) = mpsc::channel(8);
        let images = Images::new(Publisher::start(tx), &[]);
        let result: Result<(), _> = images.run(|| panic!("a decoder bug")).await;
        assert_eq!(result, Err(DecodeError::Failed("the decoder panicked".into())));
        let ok = images
            .run(|| {
                decode(
                    Input::Encoded(&encode(&halves(), ImageFormat::Png)),
                    Fit::square(2),
                    &Limits::ICON,
                )
            })
            .await
            .unwrap();
        assert_eq!((ok.width(), ok.height()), (2, 1));
    }
}
