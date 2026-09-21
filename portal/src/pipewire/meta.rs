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
}
