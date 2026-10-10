//! The compositor's own pointer images.
//!
//! Loads cursors from the Xcursor theme named by `XCURSOR_THEME` (falling back to the theme
//! called `default`) at the nominal size given by `XCURSOR_SIZE` (default 24). The `default`
//! arrow is loaded up front; other shapes (the resize arrows shown over window borders, see
//! [`Cursor::icon`]) are loaded on first use by their `cursor-icon` name and its aliases and
//! fall back to the arrow. Every image of a cursor file (all sizes, all animation frames) is
//! converted once into a [`MemoryRenderBuffer`] holding premultiplied `Argb8888` pixels, which
//! is exactly what the Xcursor file format stores and what a KMS cursor plane wants. When no
//! theme can be loaded a small procedurally drawn arrow (white with a black outline) is used
//! instead.
//!
//! Animated cursors are supported: [`Cursor::frame`] picks the frame for a point in time and
//! [`Cursor::next_frame_delay`] tells the backend when the image changes next.
//!
//! Every frame also keeps its raw pixels ([`CursorFrame::pixels`]) so the backend can convert
//! the image to an HDR output's encoding on the CPU (the cursor plane is 8-bit and copied by
//! `DrmCompositor` without any shader). Frames are identified by ([`Cursor::generation`],
//! [`CursorFrame::index`]) so such converted copies can be cached per output; the index is
//! unique across all shapes of one [`Cursor`].

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    input::pointer::CursorIcon,
    utils::{Logical, Point, Transform},
};
use tracing::{debug, info, warn};
use xcursor::{
    parser::{parse_xcursor, Image},
    CursorTheme,
};

/// Default nominal cursor size when `XCURSOR_SIZE` is unset or invalid.
const DEFAULT_SIZE: u32 = 24;

/// Counter behind [`Cursor::generation`]: every loaded cursor gets a fresh value.
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// One image of the pointer, ready for rendering.
#[derive(Debug, Clone)]
pub struct CursorFrame {
    /// Nominal size the image was designed for (the Xcursor "size" field).
    pub nominal_size: u32,
    /// Width of the image in pixels.
    pub width: u32,
    /// Height of the image in pixels.
    pub height: u32,
    /// Hotspot in image pixels, relative to the top-left corner.
    pub hotspot: Point<i32, Logical>,
    /// How long this frame is shown before the next one; zero for static cursors.
    pub delay: Duration,
    /// The pixel data (premultiplied `Argb8888`) wrapped for the renderer and the cursor plane.
    pub buffer: MemoryRenderBuffer,
    /// The same pixels as raw bytes (little-endian premultiplied ARGB, i.e. B, G, R, A in
    /// memory), `width * height * 4` bytes.
    pub pixels: Arc<[u8]>,
    /// Position of this frame in its [`Cursor`].
    pub index: usize,
    /// [`Cursor::generation`] of the cursor this frame belongs to.
    pub generation: u64,
}

/// One cursor shape with all its sizes and animation frames.
#[derive(Debug)]
struct Shape {
    frames: Vec<CursorFrame>,
}

/// The loaded pointer images: the default arrow plus every other shape loaded so far.
#[derive(Debug)]
pub struct Cursor {
    /// The theme the shapes come from (`None`: the built-in arrow only).
    theme: Option<CursorTheme>,
    theme_name: String,
    default: Shape,
    /// Other shapes by icon, `None` when the theme lacks the shape (the default is used).
    shapes: RefCell<HashMap<CursorIcon, Option<Shape>>>,
    /// Next frame index handed out (unique across shapes).
    next_index: RefCell<usize>,
    size: u32,
    generation: u64,
}

impl Cursor {
    /// Loads the cursor from the Xcursor theme selected by the environment (`XCURSOR_THEME`,
    /// `XCURSOR_SIZE`), or the fallback.
    pub fn load() -> Cursor {
        Self::load_theme(None, None)
    }

    /// Loads the `default` cursor of `theme` at nominal size `size`. Unset values fall back to
    /// `XCURSOR_THEME` / `XCURSOR_SIZE`, then to the theme called `default` and 24 pixels; a
    /// theme that cannot be loaded yields the built-in arrow.
    pub fn load_theme(theme: Option<&str>, size: Option<u32>) -> Cursor {
        let name = theme
            .map(str::to_owned)
            .or_else(|| std::env::var("XCURSOR_THEME").ok())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "default".into());
        let size = size
            .filter(|s| *s > 0)
            .or_else(|| std::env::var("XCURSOR_SIZE").ok().and_then(|s| s.parse::<u32>().ok()))
            .filter(|s| *s > 0)
            .unwrap_or(DEFAULT_SIZE);

        let theme = CursorTheme::load(&name);
        let (theme, images) = match load_shape_images(&theme, &["default", "left_ptr", "arrow"]) {
            Ok(images) if !images.is_empty() => {
                info!(theme = name, size, "loaded xcursor theme");
                (Some(theme), images)
            }
            Ok(_) => {
                warn!(theme = name, "xcursor theme has no images, using the fallback cursor");
                (None, vec![fallback_image()])
            }
            Err(err) => {
                warn!(theme = name, "unable to load xcursor theme ({err}), using the fallback cursor");
                (None, vec![fallback_image()])
            }
        };

        let mut cursor = Self::from_images(&images, size);
        cursor.theme = theme;
        cursor.theme_name = name;
        cursor
    }

    /// Creates a cursor from the built-in arrow only (used by tests and as a last resort).
    pub fn fallback() -> Cursor {
        Self::from_images(&[fallback_image()], DEFAULT_SIZE)
    }

    fn from_images(images: &[Image], size: u32) -> Cursor {
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let frames: Vec<CursorFrame> = images
            .iter()
            .enumerate()
            .map(|(index, image)| frame_from_image(image, index, generation))
            .collect();
        let next_index = frames.len();
        Cursor {
            theme: None,
            theme_name: "default".into(),
            default: Shape { frames },
            shapes: RefCell::new(HashMap::new()),
            next_index: RefCell::new(next_index),
            size,
            generation,
        }
    }

    /// Runs `f` on the shape for `icon`, loading it from the theme on first use; the default
    /// arrow stands in for shapes the theme does not have.
    fn with_shape<T>(&self, icon: CursorIcon, f: impl FnOnce(&Shape) -> T) -> T {
        if icon == CursorIcon::Default {
            return f(&self.default);
        }
        let mut shapes = self.shapes.borrow_mut();
        let shape = shapes.entry(icon).or_insert_with(|| {
            let theme = self.theme.as_ref()?;
            let mut names = vec![icon.name()];
            names.extend_from_slice(icon.alt_names());
            match load_shape_images(theme, &names) {
                Ok(images) if !images.is_empty() => {
                    let mut next_index = self.next_index.borrow_mut();
                    let frames = images
                        .iter()
                        .map(|image| {
                            let index = *next_index;
                            *next_index += 1;
                            frame_from_image(image, index, self.generation)
                        })
                        .collect();
                    debug!(theme = self.theme_name, icon = icon.name(), "loaded cursor shape");
                    Some(Shape { frames })
                }
                Ok(_) => None,
                Err(err) => {
                    debug!(theme = self.theme_name, icon = icon.name(), "no cursor shape ({err}), using the arrow");
                    None
                }
            }
        });
        f(shape.as_ref().unwrap_or(&self.default))
    }

    /// The nominal size requested through `XCURSOR_SIZE` (or the configuration).
    pub fn size(&self) -> u32 {
        self.size
    }

    /// A process-unique id of this loaded cursor; changes whenever a cursor is (re)loaded so
    /// caches keyed by frame index can tell the images apart.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Picks the default arrow's frame to show at `time` for an output scale factor of `scale`
    /// (fractional scales pick the nearest image size).
    pub fn frame(&self, scale: f64, time: Duration) -> CursorFrame {
        self.icon(CursorIcon::Default, scale, time)
    }

    /// Picks the frame of `icon` to show at `time` for an output scale factor of `scale`
    /// (the default arrow when the theme lacks the shape).
    pub fn icon(&self, icon: CursorIcon, scale: f64, time: Duration) -> CursorFrame {
        self.with_shape(icon, |shape| {
            let (index, _) = shape.frame_index(self.size, scale, time);
            shape.frames[index].clone()
        })
    }

    /// Time until the frame of `icon` shown at `time` is replaced by the next animation frame,
    /// or `None` for a static cursor.
    pub fn next_frame_delay(&self, icon: CursorIcon, scale: f64, time: Duration) -> Option<Duration> {
        self.with_shape(icon, |shape| shape.frame_index(self.size, scale, time).1)
    }
}

impl Shape {
    /// Returns the index of the frame for `time` and the remaining display time of that frame.
    fn frame_index(&self, size: u32, scale: f64, time: Duration) -> (usize, Option<Duration>) {
        let scale = if scale.is_finite() { scale.max(0.25) } else { 1.0 };
        let wanted = (size as f64 * scale).round().clamp(1.0, u32::MAX as f64) as u32;
        let candidates = self.nearest_frames(wanted);
        let total: u64 = candidates.iter().map(|&i| self.frames[i].delay.as_millis() as u64).sum();
        if total == 0 || candidates.len() < 2 {
            return (candidates[0], None);
        }
        let mut millis = (time.as_millis() as u64) % total;
        for &index in &candidates {
            let delay = self.frames[index].delay.as_millis() as u64;
            if millis < delay {
                return (index, Some(Duration::from_millis(delay - millis)));
            }
            millis -= delay;
        }
        (candidates[0], None)
    }

    /// Indices of all frames whose image dimensions match the nominal size closest to `wanted`.
    fn nearest_frames(&self, wanted: u32) -> Vec<usize> {
        let nearest = self
            .frames
            .iter()
            .min_by_key(|frame| (wanted as i64 - frame.nominal_size as i64).abs())
            .map(|frame| (frame.width, frame.height))
            .unwrap_or((0, 0));
        let indices: Vec<usize> = self
            .frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| (frame.width, frame.height) == nearest)
            .map(|(index, _)| index)
            .collect();
        if indices.is_empty() {
            vec![0]
        } else {
            indices
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum ThemeError {
    #[error("the theme has no cursor named {0:?}")]
    NoSuchCursor(String),
    #[error("cannot read the cursor file: {0}")]
    Io(#[from] std::io::Error),
    #[error("the cursor file is not a valid Xcursor file")]
    Parse,
}

/// Loads the images of the first of `names` the theme has.
fn load_shape_images(theme: &CursorTheme, names: &[&str]) -> Result<Vec<Image>, ThemeError> {
    let path = names
        .iter()
        .find_map(|name| theme.load_icon(name))
        .ok_or_else(|| ThemeError::NoSuchCursor(names.join("/")))?;
    let data = std::fs::read(path)?;
    let images = parse_xcursor(&data).ok_or(ThemeError::Parse)?;
    // Only keep images whose pixel payload is consistent with their size.
    Ok(images
        .into_iter()
        .filter(|image| {
            image.width > 0
                && image.height > 0
                && image.pixels_rgba.len() >= (image.width * image.height * 4) as usize
        })
        .collect())
}

fn frame_from_image(image: &Image, index: usize, generation: u64) -> CursorFrame {
    // `pixels_rgba` is the raw pixel payload of the file: little-endian ARGB words, i.e. the byte
    // order of DRM_FORMAT_ARGB8888, premultiplied.
    let len = (image.width * image.height * 4) as usize;
    let pixels: Arc<[u8]> = Arc::from(&image.pixels_rgba[..len.min(image.pixels_rgba.len())]);
    let buffer = MemoryRenderBuffer::from_slice(
        &pixels,
        Fourcc::Argb8888,
        (image.width as i32, image.height as i32),
        1,
        Transform::Normal,
        None,
    );
    CursorFrame {
        nominal_size: image.size,
        width: image.width,
        height: image.height,
        hotspot: (image.xhot as i32, image.yhot as i32).into(),
        delay: Duration::from_millis(u64::from(image.delay)),
        buffer,
        pixels,
        index,
        generation,
    }
}

/// The built-in arrow: `X` is the black outline, `.` the white fill, anything else transparent.
const FALLBACK_ARROW: [&str; 24] = [
    "X                       ",
    "XX                      ",
    "X.X                     ",
    "X..X                    ",
    "X...X                   ",
    "X....X                  ",
    "X.....X                 ",
    "X......X                ",
    "X.......X               ",
    "X........X              ",
    "X.........X             ",
    "X..........X            ",
    "X......XXXXXX           ",
    "X...X..X                ",
    "X..X X..X               ",
    "X.X  X..X               ",
    "XX    X..X              ",
    "X      X..X             ",
    "        X..X            ",
    "         XX             ",
    "                        ",
    "                        ",
    "                        ",
    "                        ",
];

/// Rasterises [`FALLBACK_ARROW`] into an Xcursor image (24x24, hotspot at the tip).
fn fallback_image() -> Image {
    let size = FALLBACK_ARROW.len() as u32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for row in FALLBACK_ARROW.iter() {
        let mut columns = 0;
        for cell in row.bytes() {
            // Little-endian ARGB8888: B, G, R, A.
            let (b, g, r, a) = match cell {
                b'X' => (0, 0, 0, 255),
                b'.' => (255, 255, 255, 255),
                _ => (0, 0, 0, 0),
            };
            pixels.extend_from_slice(&[b, g, r, a]);
            columns += 1;
        }
        while columns < size {
            pixels.extend_from_slice(&[0, 0, 0, 0]);
            columns += 1;
        }
    }
    Image {
        size,
        width: size,
        height: size,
        xhot: 0,
        yhot: 0,
        delay: 0,
        pixels_rgba: pixels,
        pixels_argb: Vec::new(),
    }
}

/// The size a client's cursor image is drawn at on an output of `output_scale`: its logical size
/// (the buffer's pixels over its buffer scale and its client's scale, whole units) and the
/// physical pixels that is. The client scale is XWayland's: X clients draw at the scale of the
/// outputs, so a 48 px X cursor at 1.5 is 32 logical pixels, as their windows are.
///
/// The cursor plane shows a buffer at exactly its own size, so a client's image (24 px at buffer
/// scale 1 from an X11 program, 48 px at scale 2 from a Wayland one) is resampled to that physical
/// size on the CPU ([`resample_argb8888`]) and the element is drawn 1:1. The physical size is
/// what the element's logical size rounds to at the output's scale, which is what lets the DRM
/// compositor take the copy.
pub fn client_cursor_sizes(
    buffer: (i32, i32),
    buffer_scale: i32,
    client_scale: f64,
    output_scale: f64,
) -> ((i32, i32), (i32, i32)) {
    let client_scale = if client_scale.is_finite() && client_scale > 0.0 { client_scale } else { 1.0 };
    let scale = f64::from(buffer_scale.max(1)) * client_scale;
    let logical = |pixels: i32| (f64::from(pixels) / scale).round().max(1.0) as i32;
    let physical = |logical: i32| (f64::from(logical) * output_scale).round().max(1.0) as i32;
    let logical = (logical(buffer.0), logical(buffer.1));
    (logical, (physical(logical.0), physical(logical.1)))
}

/// `pixels` (premultiplied `ARGB8888`, tightly packed, `size` wide and high) resampled to `to` with
/// bilinear filtering; a copy when the sizes match.
pub fn resample_argb8888(pixels: &[u8], size: (i32, i32), to: (i32, i32)) -> Vec<u8> {
    let (sw, sh) = (size.0.max(1) as usize, size.1.max(1) as usize);
    let (dw, dh) = (to.0.max(1) as usize, to.1.max(1) as usize);
    if (sw, sh) == (dw, dh) || pixels.len() < sw * sh * 4 {
        return pixels.to_vec();
    }
    let mut out = Vec::with_capacity(dw * dh * 4);
    let at = |x: usize, y: usize, channel: usize| f32::from(pixels[(y * sw + x) * 4 + channel]);
    for y in 0..dh {
        let fy = (((y as f32 + 0.5) * sh as f32 / dh as f32) - 0.5).clamp(0.0, (sh - 1) as f32);
        let (y0, wy) = (fy.floor() as usize, fy.fract());
        let y1 = (y0 + 1).min(sh - 1);
        for x in 0..dw {
            let fx = (((x as f32 + 0.5) * sw as f32 / dw as f32) - 0.5).clamp(0.0, (sw - 1) as f32);
            let (x0, wx) = (fx.floor() as usize, fx.fract());
            let x1 = (x0 + 1).min(sw - 1);
            for channel in 0..4 {
                let top = at(x0, y0, channel) * (1.0 - wx) + at(x1, y0, channel) * wx;
                let bottom = at(x0, y1, channel) * (1.0 - wx) + at(x1, y1, channel) * wx;
                out.push((top * (1.0 - wy) + bottom * wy).round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_arrow_is_square_and_opaque_at_the_tip() {
        let image = fallback_image();
        assert_eq!(image.width, image.height);
        assert_eq!(image.pixels_rgba.len(), (image.width * image.height * 4) as usize);
        // The tip pixel (0, 0) is part of the black outline and fully opaque.
        assert_eq!(&image.pixels_rgba[0..4], &[0, 0, 0, 255]);
        // The bottom-right corner is transparent.
        let last = image.pixels_rgba.len() - 4;
        assert_eq!(&image.pixels_rgba[last..], &[0, 0, 0, 0]);
    }

    #[test]
    fn static_cursor_has_no_next_frame() {
        let cursor = Cursor::fallback();
        let frame = cursor.frame(1.0, Duration::from_millis(1234));
        assert_eq!(frame.width, 24);
        assert_eq!(frame.hotspot, Point::from((0, 0)));
        assert_eq!(frame.index, 0);
        assert_eq!(frame.generation, cursor.generation());
        assert_eq!(frame.pixels.len(), 24 * 24 * 4);
        assert!(cursor.next_frame_delay(CursorIcon::Default, 1.0, Duration::from_secs(5)).is_none());
        // Without a theme every shape is the arrow.
        let resize = cursor.icon(CursorIcon::EwResize, 1.5, Duration::ZERO);
        assert_eq!(resize.index, 0);
        assert_eq!(resize.pixels, frame.pixels);
    }

    #[test]
    fn generations_are_unique() {
        let first = Cursor::fallback();
        let second = Cursor::fallback();
        assert_ne!(first.generation(), second.generation());
    }

    #[test]
    fn animated_cursor_cycles_frames_by_time() {
        let mut first = fallback_image();
        first.delay = 100;
        let mut second = fallback_image();
        second.delay = 50;
        let cursor = Cursor::from_images(&[first, second], DEFAULT_SIZE);
        let shape = &cursor.default;
        assert_eq!(shape.frames[1].index, 1);
        assert_eq!(shape.frame_index(DEFAULT_SIZE, 1.0, Duration::from_millis(0)), (0, Some(Duration::from_millis(100))));
        assert_eq!(shape.frame_index(DEFAULT_SIZE, 1.0, Duration::from_millis(120)), (1, Some(Duration::from_millis(30))));
        // The animation wraps around after 150 ms.
        assert_eq!(shape.frame_index(DEFAULT_SIZE, 1.0, Duration::from_millis(160)), (0, Some(Duration::from_millis(90))));
        assert_eq!(cursor.frame(1.0, Duration::from_millis(120)).index, 1);
    }

    #[test]
    fn a_client_cursor_is_drawn_at_the_physical_size_its_logical_size_rounds_to() {
        // An X11 program's 24 px image at buffer scale 1 on a 1.5 output: 36 px.
        assert_eq!(client_cursor_sizes((24, 24), 1, 1.0, 1.5), ((24, 24), (36, 36)));
        // A Wayland client's 48 px at scale 2: the same 24 logical, 36 physical.
        assert_eq!(client_cursor_sizes((48, 48), 2, 1.0, 1.5), ((24, 24), (36, 36)));
        // 32 px at scale 1 on 1.25: 40 px.
        assert_eq!(client_cursor_sizes((32, 32), 1, 1.0, 1.25), ((32, 32), (40, 40)));
        // Odd buffers at scale 2 round to whole logical units; never zero.
        assert_eq!(client_cursor_sizes((47, 3), 2, 1.0, 1.0), ((24, 2), (24, 2)));
        assert_eq!(client_cursor_sizes((1, 1), 4, 1.0, 1.0), ((1, 1), (1, 1)));
        // An X client at XWayland's scale 1.5: Breeze's 48 px image of nominal 36 (24 × 1.5) is
        // 32 logical pixels, the size Skarn draws its own 24 at, not 48.
        assert_eq!(client_cursor_sizes((48, 48), 1, 1.5, 1.5), ((32, 32), (48, 48)));
        assert_eq!(client_cursor_sizes((48, 48), 1, f64::NAN, 1.0), ((48, 48), (48, 48)));
        // The physical size is what `fits_cursor_plane` accepts.
        for (px, scale, output) in [(24, 1, 1.5), (48, 2, 1.5), (32, 1, 1.25), (64, 2, 1.75), (24, 1, 2.0)] {
            let (_, physical) = client_cursor_sizes((px, px), scale, 1.0, output);
            assert!(crate::backend::render_elements::fits_cursor_plane(physical.0 as u32, output), "{px} {scale} {output}");
        }
    }

    #[test]
    fn resampling_keeps_a_flat_image_flat_and_a_copy_a_copy() {
        let flat: Vec<u8> = (0..24 * 24).flat_map(|_| [10u8, 20, 30, 255]).collect();
        let bigger = resample_argb8888(&flat, (24, 24), (36, 36));
        assert_eq!(bigger.len(), 36 * 36 * 4);
        assert!(bigger.chunks_exact(4).all(|px| px == [10, 20, 30, 255]));
        let smaller = resample_argb8888(&flat, (24, 24), (18, 18));
        assert_eq!(smaller.len(), 18 * 18 * 4);
        assert!(smaller.chunks_exact(4).all(|px| px == [10, 20, 30, 255]));
        let copy = resample_argb8888(&flat, (24, 24), (24, 24));
        assert_eq!(copy, flat);
    }

    #[test]
    fn resampling_blends_neighbours_and_keeps_the_corners() {
        // 2x1: black then white (opaque), to 4x1.
        let two = [0u8, 0, 0, 255, 255, 255, 255, 255];
        let four = resample_argb8888(&two, (2, 1), (4, 1));
        let reds: Vec<u8> = four.chunks_exact(4).map(|px| px[0]).collect();
        assert_eq!(reds[0], 0, "{reds:?}");
        assert_eq!(reds[3], 255, "{reds:?}");
        assert!(reds[1] > 0 && reds[1] < reds[2] && reds[2] < 255, "{reds:?}");
        assert!(four.chunks_exact(4).all(|px| px[3] == 255));
        // A short buffer is returned as it is rather than read past its end.
        assert_eq!(resample_argb8888(&[1, 2, 3], (2, 2), (4, 4)), vec![1, 2, 3]);
    }
}
