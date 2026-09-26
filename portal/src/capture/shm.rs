//! shm buffers: memfds the compositor writes frames into through `wl_shm`.
//!
//! A buffer is one memfd of `width × 4`-byte rows, sized once and sealed against shrinking and
//! growing: the compositor maps it, and a file that shrank under the mapping would crash it with
//! SIGBUS. The `wl_shm_pool` is only the way to name it to the compositor and is destroyed right
//! after the one `wl_buffer` is made from it. The same fd is what a PipeWire stream hands its
//! consumers as `SPA_DATA_MemFd`.
//!
//! The portal captures into the four 8-bit RGB layouts Skarn offers. Their DRM fourccs name
//! 32-bit little-endian words, so `XRGB8888` is blue, green, red, padding in memory; `wl_shm`
//! uses the fourccs as codes, except for ARGB8888 and XRGB8888, which are 0 and 1.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;

use rustix::fs::{MemfdFlags, SealFlags};
use wayland_client::QueueHandle;
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;

use crate::media::MediaState;

/// Bytes per pixel of every layout the portal captures into.
pub const BYTES_PER_PIXEL: u32 = 4;

/// The layouts the portal captures into, opaque first: what a monitor is captured as when
/// there is a choice.
pub const OPAQUE_FIRST: &[Format] = &[Format::Xrgb8888, Format::Xbgr8888, Format::Argb8888, Format::Abgr8888];

/// The same layouts with alpha first: what a window is captured as when there is a choice, so
/// that translucent windows and rounded corners stay so.
pub const ALPHA_FIRST: &[Format] = &[Format::Argb8888, Format::Abgr8888, Format::Xrgb8888, Format::Xbgr8888];

/// The DRM fourcc of the `wl_shm` format `format`.
pub fn fourcc(format: Format) -> u32 {
    match format {
        Format::Argb8888 => u32::from_le_bytes(*b"AR24"),
        Format::Xrgb8888 => u32::from_le_bytes(*b"XR24"),
        other => other.into(),
    }
}

/// A DRM fourcc as its four characters (`XR24`), or in hex when they are not printable.
pub fn fourcc_name(code: u32) -> String {
    let bytes = code.to_le_bytes();
    if bytes.iter().all(|byte| byte.is_ascii_graphic() || *byte == b' ') {
        bytes
            .iter()
            .map(|byte| char::from(*byte))
            .collect::<String>()
            .trim_end()
            .to_owned()
    } else {
        format!("{code:#010x}")
    }
}

/// A `wl_shm` format code as the fourcc it stands for (`XR24`).
pub fn shm_name(code: u32) -> String {
    match Format::try_from(code) {
        Ok(format) => fourcc_name(fourcc(format)),
        Err(()) => fourcc_name(code),
    }
}

/// Where red, green and blue sit in a pixel's four bytes, for the layouts the portal captures
/// into.
pub fn rgb_offsets(format: Format) -> Option<[usize; 3]> {
    match format {
        Format::Xrgb8888 | Format::Argb8888 => Some([2, 1, 0]),
        Format::Xbgr8888 | Format::Abgr8888 => Some([0, 1, 2]),
        _ => None,
    }
}

/// A memfd holding one image.
#[derive(Debug)]
pub struct ShmBuffer {
    fd: OwnedFd,
    width: u32,
    height: u32,
    format: Format,
}

impl ShmBuffer {
    /// Creates the memfd for a `width` × `height` image in `format`, which must be one of the
    /// 4-byte layouts. Fails when the system refuses the memory, or when the image is larger
    /// than `wl_shm` can describe.
    pub fn new(width: u32, height: u32, format: Format) -> io::Result<Self> {
        if rgb_offsets(format).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is not a layout the portal captures into",
                    fourcc_name(fourcc(format))
                ),
            ));
        }
        let len = u64::from(width) * u64::from(BYTES_PER_PIXEL) * u64::from(height);
        if width == 0 || height == 0 || i32::try_from(len).is_err() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a {width}x{height} buffer does not fit a wl_shm pool"),
            ));
        }
        let fd = rustix::fs::memfd_create(
            "xdg-desktop-portal-skarn",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;
        rustix::fs::ftruncate(&fd, len)?;
        rustix::fs::fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL)?;
        Ok(ShmBuffer {
            fd,
            width,
            height,
            format,
        })
    }

    /// Names the memfd to the compositor as a `wl_buffer` of the whole image.
    pub fn create_wl_buffer(&self, shm: &WlShm, qh: &QueueHandle<MediaState>) -> WlBuffer {
        // `new` checked that these fit an i32.
        let pool = shm.create_pool(self.fd.as_fd(), self.data_len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            self.width as i32,
            self.height as i32,
            self.stride() as i32,
            self.format,
            qh,
            (),
        );
        // The buffer keeps the pool's memory.
        pool.destroy();
        buffer
    }

    /// The memfd, for a PipeWire stream to share.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// The DRM fourcc of the layout.
    pub fn fourcc(&self) -> u32 {
        fourcc(self.format)
    }

    /// Bytes per row.
    pub fn stride(&self) -> u32 {
        self.width * BYTES_PER_PIXEL
    }

    /// Bytes of the whole image.
    pub fn data_len(&self) -> usize {
        self.stride() as usize * self.height as usize
    }

    /// A copy of the image, row after row. Only for the tools and tests: a stream never reads
    /// what it hands on.
    pub fn read(&self) -> io::Result<Vec<u8>> {
        let file = File::from(self.fd.try_clone()?);
        let mut data = vec![0; self.data_len()];
        file.read_exact_at(&mut data, 0)?;
        Ok(data)
    }
}

// Neither needs an answer: a pool has no events, and `release` is about surfaces, which the
// compositor only reads, not about buffers it writes captures into.
wayland_client::delegate_noop!(MediaState: WlShmPool);
wayland_client::delegate_noop!(MediaState: ignore WlBuffer);

#[cfg(test)]
mod tests {
    use rustix::fs::SealFlags;

    use super::*;

    #[test]
    fn a_buffer_is_a_sealed_memfd_of_the_image() {
        let buffer = ShmBuffer::new(5, 3, Format::Argb8888).unwrap();
        assert_eq!((buffer.size(), buffer.stride(), buffer.data_len()), ((5, 3), 20, 60));
        assert_eq!(rustix::fs::fstat(buffer.fd()).unwrap().st_size, 60);
        let seals = rustix::fs::fcntl_get_seals(buffer.fd()).unwrap();
        assert!(
            seals.contains(SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL),
            "{seals:?}"
        );
        assert!(rustix::fs::ftruncate(buffer.fd(), 10).is_err(), "shrinking is sealed");
        assert_eq!(buffer.read().unwrap(), vec![0; 60]);

        // What the compositor writes is what is read.
        let file = File::from(buffer.fd().try_clone_to_owned().unwrap());
        file.write_all_at(&[1, 2, 3, 4], 20).unwrap();
        let data = buffer.read().unwrap();
        assert_eq!(data[20..24], [1, 2, 3, 4]);
        assert_eq!(buffer.fourcc(), u32::from_le_bytes(*b"AR24"));
    }

    #[test]
    fn impossible_buffers_are_refused() {
        for (width, height) in [(0, 10), (10, 0), (65_536, 65_536)] {
            let err = ShmBuffer::new(width, height, Format::Xrgb8888).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{width}x{height}");
        }
        let err = ShmBuffer::new(8, 8, Format::Rgb565).unwrap_err();
        assert!(err.to_string().contains("RG16"), "{err}");
    }

    #[test]
    fn formats_are_named_by_their_fourccs() {
        assert_eq!(shm_name(0), "AR24");
        assert_eq!(shm_name(1), "XR24");
        assert_eq!(shm_name(Format::Xbgr8888.into()), "XB24");
        assert_eq!(shm_name(u32::from_le_bytes(*b"XR30")), "XR30");
        assert_eq!(fourcc_name(0x0000_0001), "0x00000001");
        assert_eq!(fourcc(Format::Abgr8888), u32::from_le_bytes(*b"AB24"));
    }

    #[test]
    fn layouts() {
        assert_eq!(rgb_offsets(Format::Xrgb8888), Some([2, 1, 0]), "B G R X in memory");
        assert_eq!(rgb_offsets(Format::Abgr8888), Some([0, 1, 2]), "R G B A in memory");
        assert_eq!(rgb_offsets(Format::Rgb888), None);
        for order in [OPAQUE_FIRST, ALPHA_FIRST] {
            assert!(order.iter().all(|format| rgb_offsets(*format).is_some()));
        }
        assert_eq!(OPAQUE_FIRST[0], Format::Xrgb8888);
        assert_eq!(ALPHA_FIRST[0], Format::Argb8888);
    }
}
