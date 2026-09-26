//! The metadata of every buffer a stream queues: the header, the damage and the transform
//! (`params::metas` asks for them).
//!
//! * **Header:** `pts` is the frame's presentation time in nanoseconds on CLOCK_MONOTONIC, which
//!   is PipeWire's convention for video timestamps; `seq` counts the capture's frames, so a gap
//!   is a frame the stream dropped.
//! * **VideoDamage:** what changed since the previous buffer the consumer got, as an array of
//!   regions whose size the consumer chose (16 at most): more rectangles than fit are merged into
//!   the last one, and a shorter list ends with an empty region, as xdg-desktop-portal-wlr does.
//! * **VideoTransform:** how the content lies in the buffer. `wl_output`'s transforms and SPA's
//!   share their numbering and their direction (counter-clockwise), so the value carries over.
//! * **Cursor** (the Metadata cursor mode only): the pointer beside the frame, as OBS and
//!   libwebrtc read it ([`CursorMeta`]). `id` is 1 while the pointer is over the source, with
//!   `position`, where its hotspot is in the frame, and `hotspot`, where it is in the image; 0
//!   while it is not, which both consumers take as "draw no pointer". The image follows in a
//!   `spa_meta_bitmap` only when the consumer does not have it yet (`bitmap_offset` 0 otherwise,
//!   and consumers keep the last one): premultiplied `BGRA` in rows of exactly `width × 4`
//!   bytes, since OBS ignores the stride and libwebrtc copies the bytes as they are. An image
//!   larger than the metadata holds is scaled down to fit ([`fitted_size`]).
//!
//! A consumer that did not negotiate a metadata type gets buffers without it; writing it is then
//! skipped.

use std::mem::size_of;
use std::time::Duration;

use ::pipewire::spa::sys;
use wayland_client::protocol::wl_output::Transform;

use crate::capture::buffers::{Rect, merge_overflow};

/// What a buffer's metadata says about the frame in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameMeta {
    /// The presentation time on CLOCK_MONOTONIC.
    pub pts: Duration,
    pub seq: u64,
    /// What changed since the previous buffer the consumer got, inside the buffer.
    pub damage: Vec<Rect>,
    pub transform: Transform,
}

/// The `id` of the pointer while it is over the source: any but 0, which means "no pointer".
pub const CURSOR_ID: u32 = 1;

/// A pointer image: premultiplied ARGB8888 (blue, green, red, alpha in memory, which is SPA's
/// `BGRA`), in rows of `width × 4` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bitmap {
    /// Width and height in pixels.
    pub size: (u32, u32),
    pub pixels: Vec<u8>,
}

/// What a buffer's cursor metadata says about the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorMeta<'a> {
    /// Where the pointer's hotspot is in the frame (it may lie outside when only part of the
    /// image reaches in), while the pointer is over the source; `None` while it is not.
    pub position: Option<(i32, i32)>,
    /// Where the hotspot is in the image.
    pub hotspot: (i32, i32),
    /// The image, once there is one.
    pub image: Option<&'a Bitmap>,
    /// The consumer does not have the image yet: it goes with the buffer.
    pub new_image: bool,
}

/// The bytes of cursor metadata that hold an image of `width` × `height` pixels: the
/// `spa_meta_cursor`, the `spa_meta_bitmap` after it, then the pixels.
pub const fn cursor_meta_size(width: u32, height: u32) -> usize {
    size_of::<sys::spa_meta_cursor>() + size_of::<sys::spa_meta_bitmap>() + (width * height * 4) as usize
}

/// The SPA value of `transform`.
pub fn transform_value(transform: Transform) -> u32 {
    match transform {
        Transform::Normal => sys::SPA_META_TRANSFORMATION_None,
        Transform::_90 => sys::SPA_META_TRANSFORMATION_90,
        Transform::_180 => sys::SPA_META_TRANSFORMATION_180,
        Transform::_270 => sys::SPA_META_TRANSFORMATION_270,
        Transform::Flipped => sys::SPA_META_TRANSFORMATION_Flipped,
        Transform::Flipped90 => sys::SPA_META_TRANSFORMATION_Flipped90,
        Transform::Flipped180 => sys::SPA_META_TRANSFORMATION_Flipped180,
        Transform::Flipped270 => sys::SPA_META_TRANSFORMATION_Flipped270,
        _ => sys::SPA_META_TRANSFORMATION_None,
    }
}

/// The regions to write for `damage` into room for `capacity` of them: at most `capacity`, the
/// overflow merged into the last, and an empty one after the last when there is room.
pub fn damage_regions(damage: &[Rect], capacity: usize) -> Vec<sys::spa_region> {
    if capacity == 0 {
        return Vec::new();
    }
    let mut regions: Vec<sys::spa_region> = merge_overflow(damage.iter().copied(), capacity)
        .into_iter()
        .map(|rect| sys::spa_region {
            position: sys::spa_point { x: rect.x, y: rect.y },
            size: sys::spa_rectangle {
                width: rect.width.max(0) as u32,
                height: rect.height.max(0) as u32,
            },
        })
        .collect();
    if regions.len() < capacity {
        regions.push(sys::spa_region {
            position: sys::spa_point { x: 0, y: 0 },
            size: sys::spa_rectangle { width: 0, height: 0 },
        });
    }
    regions
}

/// The size an image of `size` is scaled down to so that its pixels fit `room` bytes, keeping
/// its aspect: `size` itself when they fit, `None` when not even one pixel does.
pub fn fitted_size((width, height): (u32, u32), room: usize) -> Option<(u32, u32)> {
    let fits = room / 4;
    if fits == 0 || width == 0 || height == 0 {
        return None;
    }
    let pixels = width as usize * height as usize;
    if pixels <= fits {
        return Some((width, height));
    }
    let scale = (fits as f64 / pixels as f64).sqrt();
    let mut size = (
        ((f64::from(width) * scale) as u32).max(1),
        ((f64::from(height) * scale) as u32).max(1),
    );
    // Rounding may leave it a row or a column too large.
    while size.0 as usize * size.1 as usize > fits {
        if size.0 >= size.1 {
            size.0 -= 1;
        } else {
            size.1 -= 1;
        }
    }
    Some(size)
}

/// `bitmap` scaled down to `size`, no larger than it: each pixel is the average of the pixels it
/// covers, which is right for premultiplied alpha.
pub fn scale_down(bitmap: &Bitmap, size: (u32, u32)) -> Bitmap {
    let (width, height) = bitmap.size;
    let (target_width, target_height) = size;
    let stride = width as usize * 4;
    let mut pixels = Vec::with_capacity(target_width as usize * target_height as usize * 4);
    for row in 0..target_height {
        let (top, bottom) = span(row, target_height, height);
        for column in 0..target_width {
            let (left, right) = span(column, target_width, width);
            let mut sums = [0_u32; 4];
            for y in top..bottom {
                let line = &bitmap.pixels[y as usize * stride..];
                for x in left..right {
                    let pixel = &line[x as usize * 4..x as usize * 4 + 4];
                    for (sum, channel) in sums.iter_mut().zip(pixel) {
                        *sum += u32::from(*channel);
                    }
                }
            }
            let count = (bottom - top) * (right - left);
            pixels.extend(sums.map(|sum| ((sum + count / 2) / count) as u8));
        }
    }
    Bitmap { size, pixels }
}

/// The source pixels that pixel `index` of `target` covers, of `source` pixels: at least one.
fn span(index: u32, target: u32, source: u32) -> (u32, u32) {
    let start = (u64::from(index) * u64::from(source) / u64::from(target)) as u32;
    let end = (u64::from(index + 1) * u64::from(source) / u64::from(target)) as u32;
    (start, end.max(start + 1))
}

/// `point` of an image of `size`, in the image scaled to `scaled`.
fn scale_point((x, y): (i32, i32), size: (u32, u32), scaled: (u32, u32)) -> (i32, i32) {
    let scale = |value: i32, from: u32, to: u32| (i64::from(value) * i64::from(to) / i64::from(from.max(1))) as i32;
    (scale(x, size.0, scaled.0), scale(y, size.1, scaled.1))
}

/// Writes `cursor` into `meta`, the memory of a buffer's cursor metadata: the `spa_meta_cursor`,
/// and when the image is to be sent and a pixel of it fits after the `spa_meta_bitmap`, those
/// two. An image larger than the room is scaled down, and its hotspot with it in every buffer.
/// Returns false, writing nothing, when not even the `spa_meta_cursor` fits.
pub fn fill_cursor(meta: &mut [u8], cursor: &CursorMeta) -> bool {
    let cursor_size = size_of::<sys::spa_meta_cursor>();
    let bitmap_size = size_of::<sys::spa_meta_bitmap>();
    if meta.len() < cursor_size {
        return false;
    }
    let room = meta.len().saturating_sub(cursor_size + bitmap_size);
    let fitted = cursor
        .image
        .and_then(|image| fitted_size(image.size, room).map(|size| (image, size)));
    let hotspot = fitted.map_or(cursor.hotspot, |(image, size)| {
        scale_point(cursor.hotspot, image.size, size)
    });
    let sent = fitted.filter(|_| cursor.new_image && cursor.position.is_some());
    let point = |(x, y): (i32, i32)| sys::spa_point { x, y };
    let header = match cursor.position {
        Some(position) => sys::spa_meta_cursor {
            id: CURSOR_ID,
            flags: 0,
            position: point(position),
            hotspot: point(hotspot),
            bitmap_offset: if sent.is_some() { cursor_size as u32 } else { 0 },
        },
        None => sys::spa_meta_cursor {
            id: 0,
            flags: 0,
            position: point((0, 0)),
            hotspot: point((0, 0)),
            bitmap_offset: 0,
        },
    };
    // SAFETY: `meta` holds at least a `spa_meta_cursor`, written unaligned.
    unsafe { meta.as_mut_ptr().cast::<sys::spa_meta_cursor>().write_unaligned(header) };
    if let Some((image, size)) = sent {
        let scaled;
        let bitmap = if size == image.size {
            image
        } else {
            scaled = scale_down(image, size);
            &scaled
        };
        let (width, height) = bitmap.size;
        let header = sys::spa_meta_bitmap {
            format: sys::SPA_VIDEO_FORMAT_BGRA,
            size: sys::spa_rectangle { width, height },
            stride: (width * 4) as i32,
            offset: bitmap_size as u32,
        };
        let rest = &mut meta[cursor_size..];
        // SAFETY: the room was measured after a `spa_meta_bitmap`, written unaligned.
        unsafe { rest.as_mut_ptr().cast::<sys::spa_meta_bitmap>().write_unaligned(header) };
        rest[bitmap_size..bitmap_size + bitmap.pixels.len()].copy_from_slice(&bitmap.pixels);
    }
    true
}

/// Writes `cursor` into the cursor metadata of `buffer`, if it has any ([`fill_cursor`]).
///
/// # Safety
///
/// As [`write`].
pub unsafe fn write_cursor(buffer: *mut sys::spa_buffer, cursor: &CursorMeta) {
    // SAFETY: the caller vouches for the buffer; the slice is the meta's own memory.
    unsafe {
        let Some(meta) = sys::spa_buffer_find_meta(buffer, sys::SPA_META_Cursor).as_ref() else {
            return;
        };
        if meta.data.is_null() {
            return;
        }
        let memory = std::slice::from_raw_parts_mut(meta.data.cast::<u8>(), meta.size as usize);
        fill_cursor(memory, cursor);
    }
}

/// Writes `meta` into the metadata of `buffer`.
///
/// # Safety
///
/// `buffer` must be a valid `spa_buffer` whose metas point at memory of their stated sizes, as
/// PipeWire's buffers do, and nothing else may access that memory meanwhile.
pub unsafe fn write(buffer: *mut sys::spa_buffer, meta: &FrameMeta) {
    // SAFETY: the caller vouches for the buffer; each pointer is checked for its type's size.
    unsafe {
        let header = sys::spa_buffer_find_meta_data(buffer, sys::SPA_META_Header, size_of::<sys::spa_meta_header>())
            .cast::<sys::spa_meta_header>();
        if let Some(header) = header.as_mut() {
            *header = sys::spa_meta_header {
                flags: 0,
                offset: 0,
                pts: i64::try_from(meta.pts.as_nanos()).unwrap_or(i64::MAX),
                dts_offset: 0,
                seq: meta.seq,
            };
        }

        if let Some(damage) = sys::spa_buffer_find_meta(buffer, sys::SPA_META_VideoDamage).as_ref() {
            let capacity = damage.size as usize / size_of::<sys::spa_meta_region>();
            let regions = damage_regions(&meta.damage, capacity);
            let first = damage.data.cast::<sys::spa_meta_region>();
            for (index, region) in regions.into_iter().enumerate() {
                first.add(index).write_unaligned(sys::spa_meta_region { region });
            }
        }

        let transform = sys::spa_buffer_find_meta_data(
            buffer,
            sys::SPA_META_VideoTransform,
            size_of::<sys::spa_meta_videotransform>(),
        )
        .cast::<sys::spa_meta_videotransform>();
        if let Some(transform) = transform.as_mut() {
            transform.transform = transform_value(meta.transform);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;
    use std::ptr;

    use super::*;

    fn region(x: i32, y: i32, width: u32, height: u32) -> sys::spa_region {
        sys::spa_region {
            position: sys::spa_point { x, y },
            size: sys::spa_rectangle { width, height },
        }
    }

    #[test]
    fn transforms_keep_their_numbering() {
        let all = [
            Transform::Normal,
            Transform::_90,
            Transform::_180,
            Transform::_270,
            Transform::Flipped,
            Transform::Flipped90,
            Transform::Flipped180,
            Transform::Flipped270,
        ];
        for transform in all {
            assert_eq!(transform_value(transform), u32::from(transform));
        }
        assert_eq!(transform_value(Transform::_90), sys::SPA_META_TRANSFORMATION_90);
    }

    #[test]
    fn damage_is_merged_and_terminated() {
        let rects: Vec<Rect> = (0..20).map(|i| Rect::new(i * 10, 0, 5, 5)).collect();
        let regions = damage_regions(&rects, 16);
        assert_eq!(regions.len(), 16, "no room for the end marker");
        assert_eq!(regions[0], region(0, 0, 5, 5));
        assert_eq!(regions[15], region(150, 0, 45, 5), "the rest merged into the last");

        let regions = damage_regions(&rects[..2], 16);
        assert_eq!(regions, [region(0, 0, 5, 5), region(10, 0, 5, 5), region(0, 0, 0, 0)]);
        assert_eq!(damage_regions(&[], 4), [region(0, 0, 0, 0)], "nothing changed");
        assert_eq!(
            damage_regions(&rects, 1),
            [region(0, 0, 195, 5)],
            "one region holds it all"
        );
        assert!(damage_regions(&rects, 0).is_empty());
    }

    /// A buffer as PipeWire lays one out: metas pointing at memory of their sizes.
    struct TestBuffer {
        /// u64s for the alignment of the header.
        memory: Vec<Vec<u64>>,
        metas: Vec<sys::spa_meta>,
        buffer: sys::spa_buffer,
    }

    impl TestBuffer {
        fn new(metas: &[(u32, usize)]) -> Box<TestBuffer> {
            let mut memory: Vec<Vec<u64>> = metas.iter().map(|(_, size)| vec![u64::MAX; size.div_ceil(8)]).collect();
            let metas: Vec<sys::spa_meta> = metas
                .iter()
                .zip(&mut memory)
                .map(|((type_, size), memory)| sys::spa_meta {
                    type_: *type_,
                    size: *size as u32,
                    data: memory.as_mut_ptr().cast::<c_void>(),
                })
                .collect();
            let mut test = Box::new(TestBuffer {
                memory,
                metas,
                buffer: sys::spa_buffer {
                    n_metas: 0,
                    n_datas: 0,
                    metas: ptr::null_mut(),
                    datas: ptr::null_mut(),
                },
            });
            test.buffer.n_metas = test.metas.len() as u32;
            test.buffer.metas = test.metas.as_mut_ptr();
            test
        }

        fn bytes(&self, index: usize) -> &[u8] {
            let memory = &self.memory[index];
            // SAFETY: plain integers, reinterpreted as bytes of the same memory.
            unsafe { std::slice::from_raw_parts(memory.as_ptr().cast::<u8>(), memory.len() * 8) }
        }
    }

    fn meta() -> FrameMeta {
        FrameMeta {
            pts: Duration::new(1000, 16_666_667),
            seq: 7,
            damage: vec![Rect::new(1, 2, 3, 4), Rect::new(10, 20, 30, 40)],
            transform: Transform::_180,
        }
    }

    #[test]
    fn every_negotiated_meta_is_written() {
        let region_size = size_of::<sys::spa_meta_region>();
        let mut test = TestBuffer::new(&[
            (sys::SPA_META_Header, size_of::<sys::spa_meta_header>()),
            (sys::SPA_META_VideoDamage, 4 * region_size),
            (sys::SPA_META_VideoTransform, size_of::<sys::spa_meta_videotransform>()),
        ]);
        // SAFETY: the test buffer's metas point at memory of their sizes.
        unsafe { write(&mut test.buffer, &meta()) };

        // SAFETY: the memory holds what `write` put there, in the C layouts.
        let header = unsafe { test.memory[0].as_ptr().cast::<sys::spa_meta_header>().read() };
        assert_eq!(
            header,
            sys::spa_meta_header {
                flags: 0,
                offset: 0,
                pts: 1_000_016_666_667,
                dts_offset: 0,
                seq: 7,
            }
        );
        let regions: Vec<sys::spa_region> = test
            .bytes(1)
            .chunks_exact(region_size)
            .map(|bytes| {
                // SAFETY: each chunk is one region's bytes.
                unsafe { bytes.as_ptr().cast::<sys::spa_meta_region>().read_unaligned().region }
            })
            .collect();
        assert_eq!(
            regions[..3],
            [region(1, 2, 3, 4), region(10, 20, 30, 40), region(0, 0, 0, 0)]
        );
        assert_eq!(regions[3].size.width, u32::MAX, "nothing written past the end marker");
        assert_eq!(test.bytes(2)[..4], sys::SPA_META_TRANSFORMATION_180.to_ne_bytes());
    }

    #[test]
    fn metas_the_consumer_did_not_negotiate_are_skipped() {
        // Only the damage, and room for a single region.
        let mut test = TestBuffer::new(&[(sys::SPA_META_VideoDamage, size_of::<sys::spa_meta_region>())]);
        // SAFETY: as above.
        unsafe { write(&mut test.buffer, &meta()) };
        // SAFETY: as above.
        let only = unsafe { test.memory[0].as_ptr().cast::<sys::spa_meta_region>().read().region };
        assert_eq!(only, region(1, 2, 39, 58), "both rectangles in one");

        // A header too small to hold one is not written into.
        let mut test = TestBuffer::new(&[(sys::SPA_META_Header, 8)]);
        // SAFETY: as above.
        unsafe { write(&mut test.buffer, &meta()) };
        assert_eq!(test.memory[0], [u64::MAX]);
    }

    /// A 3 × 2 image whose every byte tells where it is: pixel `i`, channel `c` is `i * 4 + c`.
    fn image() -> Bitmap {
        Bitmap {
            size: (3, 2),
            pixels: (0..24).collect(),
        }
    }

    /// What cursor metadata `bytes` holds: the `spa_meta_cursor`, and the `spa_meta_bitmap` with
    /// its pixels when it has one.
    fn read_cursor(bytes: &[u8]) -> (sys::spa_meta_cursor, Option<(sys::spa_meta_bitmap, Vec<u8>)>) {
        // SAFETY: the bytes are at least a spa_meta_cursor long, read unaligned.
        let cursor = unsafe { bytes.as_ptr().cast::<sys::spa_meta_cursor>().read_unaligned() };
        if cursor.bitmap_offset == 0 {
            return (cursor, None);
        }
        let rest = &bytes[cursor.bitmap_offset as usize..];
        // SAFETY: as above, for the spa_meta_bitmap the offset names.
        let bitmap = unsafe { rest.as_ptr().cast::<sys::spa_meta_bitmap>().read_unaligned() };
        let length = bitmap.stride as usize * bitmap.size.height as usize;
        let pixels = rest[bitmap.offset as usize..bitmap.offset as usize + length].to_vec();
        (cursor, Some((bitmap, pixels)))
    }

    fn point(x: i32, y: i32) -> sys::spa_point {
        sys::spa_point { x, y }
    }

    #[test]
    fn the_cursor_meta_is_laid_out_as_consumers_read_it() {
        assert_eq!(size_of::<sys::spa_meta_cursor>(), 28);
        assert_eq!(size_of::<sys::spa_meta_bitmap>(), 20);
        assert_eq!(cursor_meta_size(256, 256), 48 + 256 * 256 * 4);

        let image = image();
        let mut memory = vec![0xaa_u8; cursor_meta_size(4, 4)];
        let mut cursor = CursorMeta {
            position: Some((10, -3)),
            hotspot: (1, 1),
            image: Some(&image),
            new_image: true,
        };
        assert!(fill_cursor(&mut memory, &cursor));
        let (header, bitmap) = read_cursor(&memory);
        assert_eq!(
            (header.id, header.flags, header.position, header.hotspot),
            (CURSOR_ID, 0, point(10, -3), point(1, 1))
        );
        assert_eq!(header.bitmap_offset, 28, "the bitmap right after the cursor");
        let (bitmap, pixels) = bitmap.expect("the image goes with it");
        assert_eq!(bitmap.format, sys::SPA_VIDEO_FORMAT_BGRA);
        assert_eq!((bitmap.size.width, bitmap.size.height), (3, 2));
        assert_eq!(bitmap.stride, 12, "rows of exactly width × 4 bytes");
        assert_eq!(bitmap.offset, 20, "the pixels right after the bitmap");
        assert_eq!(pixels, image.pixels);
        assert_eq!(memory[48 + 24..], [0xaa; 40], "nothing written past the image");

        // Once the consumer has it: the position and the hotspot alone.
        cursor.new_image = false;
        cursor.position = Some((11, 0));
        assert!(fill_cursor(&mut memory, &cursor));
        let (header, bitmap) = read_cursor(&memory);
        assert_eq!(
            (header.id, header.position, header.hotspot),
            (CURSOR_ID, point(11, 0), point(1, 1))
        );
        assert!(bitmap.is_none());

        // Not over the source: no pointer, and the image waits.
        cursor.position = None;
        cursor.new_image = true;
        assert!(fill_cursor(&mut memory, &cursor));
        let (header, bitmap) = read_cursor(&memory);
        assert_eq!((header.id, header.bitmap_offset), (0, 0));
        assert!(bitmap.is_none());

        // Inside before its first image arrived: the position without one.
        let cursor = CursorMeta {
            position: Some((5, 5)),
            hotspot: (0, 0),
            image: None,
            new_image: true,
        };
        assert!(fill_cursor(&mut memory, &cursor));
        let (header, bitmap) = read_cursor(&memory);
        assert_eq!(
            (header.id, header.position, header.bitmap_offset),
            (CURSOR_ID, point(5, 5), 0)
        );
        assert!(bitmap.is_none());
    }

    #[test]
    fn a_small_cursor_meta_holds_what_fits() {
        let image = image();
        let cursor = CursorMeta {
            position: Some((1, 2)),
            hotspot: (0, 1),
            image: Some(&image),
            new_image: true,
        };
        // Not even the spa_meta_cursor: nothing written.
        let mut memory = vec![0xaa_u8; 27];
        assert!(!fill_cursor(&mut memory, &cursor));
        assert_eq!(memory, [0xaa; 27]);
        // The cursor, but no pixel after the bitmap's header: the position alone.
        for size in [28, 48, 51] {
            let mut memory = vec![0xaa_u8; size];
            assert!(fill_cursor(&mut memory, &cursor));
            let (header, bitmap) = read_cursor(&memory);
            assert_eq!(
                (header.id, header.position, header.bitmap_offset),
                (CURSOR_ID, point(1, 2), 0)
            );
            assert!(bitmap.is_none(), "{size} bytes");
        }
    }

    #[test]
    fn images_that_do_not_fit_are_scaled_down() {
        assert_eq!(fitted_size((256, 256), 256 * 256 * 4), Some((256, 256)));
        assert_eq!(
            fitted_size((300, 150), 256 * 256 * 4),
            Some((300, 150)),
            "fits as it is"
        );
        // Half the pixels: each side by √2, the aspect kept.
        assert_eq!(fitted_size((512, 256), 256 * 256 * 4), Some((362, 181)));
        assert_eq!(fitted_size((4, 4), 16), Some((2, 2)));
        assert_eq!(fitted_size((1, 100), 40), Some((1, 10)), "never below one pixel a side");
        assert_eq!(fitted_size((5, 5), 3), None, "not one pixel fits");
        assert_eq!(fitted_size((0, 5), 400), None);

        // Each pixel the average of the four it covers: opaque white and transparent make half.
        let white = [255_u8; 4];
        let clear = [0_u8; 4];
        let mut pixels = Vec::new();
        for row in 0..4 {
            for column in 0..4 {
                let pixel = match (row < 2, column < 2) {
                    (true, true) if (row + column) % 2 == 0 => white,
                    (true, true) => clear,
                    (true, false) => [10, 20, 30, 40],
                    (false, _) => white,
                };
                pixels.extend(pixel);
            }
        }
        let big = Bitmap { size: (4, 4), pixels };
        let small = scale_down(&big, (2, 2));
        assert_eq!(small.size, (2, 2));
        assert_eq!(
            small.pixels,
            [[128; 4], [10, 20, 30, 40], white, white].concat(),
            "premultiplied channels averaged alike"
        );

        // Through the metadata: room for 2 × 2 pixels, and the hotspot scaled with the image in
        // every buffer, with the image or without.
        let mut memory = vec![0_u8; cursor_meta_size(2, 2)];
        let mut cursor = CursorMeta {
            position: Some((40, 30)),
            hotspot: (3, 2),
            image: Some(&big),
            new_image: true,
        };
        assert!(fill_cursor(&mut memory, &cursor));
        let (header, bitmap) = read_cursor(&memory);
        assert_eq!((header.position, header.hotspot), (point(40, 30), point(1, 1)));
        let (bitmap, pixels) = bitmap.unwrap();
        assert_eq!((bitmap.size.width, bitmap.size.height, bitmap.stride), (2, 2, 8));
        assert_eq!(pixels, small.pixels);
        cursor.new_image = false;
        assert!(fill_cursor(&mut memory, &cursor));
        assert_eq!(read_cursor(&memory).0.hotspot, point(1, 1));
    }

    #[test]
    fn the_cursor_goes_into_the_buffers_cursor_meta() {
        let image = image();
        let cursor = CursorMeta {
            position: Some((7, 8)),
            hotspot: (2, 1),
            image: Some(&image),
            new_image: true,
        };
        let mut test = TestBuffer::new(&[
            (sys::SPA_META_Header, size_of::<sys::spa_meta_header>()),
            (sys::SPA_META_Cursor, cursor_meta_size(8, 8)),
        ]);
        // SAFETY: the test buffer's metas point at memory of their sizes.
        unsafe { write_cursor(&mut test.buffer, &cursor) };
        let (header, bitmap) = read_cursor(test.bytes(1));
        assert_eq!(
            (header.id, header.position, header.hotspot),
            (CURSOR_ID, point(7, 8), point(2, 1))
        );
        assert_eq!(bitmap.unwrap().1, image.pixels);
        assert_eq!(test.memory[0], [u64::MAX; 4], "the header is not the cursor's");

        // A consumer that did not ask for the pointer.
        let mut test = TestBuffer::new(&[(sys::SPA_META_Header, size_of::<sys::spa_meta_header>())]);
        // SAFETY: as above.
        unsafe { write_cursor(&mut test.buffer, &cursor) };
        assert_eq!(test.memory[0], [u64::MAX; 4]);
    }
}
