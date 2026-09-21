//! The pixel formats of a stream, in the three spellings that meet in the portal.
//!
//! Skarn names a layout by its DRM fourcc in dma-buf constraints and by its `wl_shm` code in shm
//! ones (the fourcc, except 0 and 1 for ARGB8888 and XRGB8888); PipeWire consumers know it as an
//! SPA video format. A DRM fourcc names a little-endian 32-bit word and an SPA format the bytes
//! in memory, so `XRGB8888` is `BGRx`. [`FORMATS`] ties the three together.
//!
//! The 8-bit layouts are what shm captures use, opaque ones first for a monitor and ones with
//! alpha first for a window (`capture/shm.rs` has both orders). The 10-bit ones only ever travel
//! as dma-bufs the GPU could allocate, after every 8-bit one ([`dmabuf_order`]): a consumer that
//! takes the first format it understands must not end up with a layout it handles worse.

use ::pipewire::spa::param::video::VideoFormat;
use wayland_client::protocol::wl_shm::Format;

use crate::capture::constraints::Constraints;
use crate::capture::shm::fourcc_name;

/// One layout in its three spellings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    /// The DRM fourcc (`XR24`).
    pub fourcc: u32,
    /// How PipeWire consumers name it.
    pub video: VideoFormat,
    /// The `wl_shm` format, whose code is the fourcc except for ARGB8888 and XRGB8888.
    pub shm: Format,
    /// The fourth byte (or the top two bits) is alpha rather than padding.
    pub alpha: bool,
    /// 10 bits a channel: never captured through shm.
    pub deep: bool,
}

impl PixelFormat {
    /// The `wl_shm` code Skarn's `shm_format` events carry.
    pub fn shm_code(&self) -> u32 {
        self.shm.into()
    }

    /// Whether shm captures can use it: the 8-bit layouts.
    pub fn shm_capable(&self) -> bool {
        !self.deep
    }

    /// The fourcc as its four characters, for the log.
    pub fn name(&self) -> String {
        fourcc_name(self.fourcc)
    }
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*code)
}

/// Every layout the portal streams, the 8-bit ones first.
pub const FORMATS: [PixelFormat; 8] = [
    PixelFormat {
        fourcc: fourcc(b"XR24"),
        video: VideoFormat::BGRx,
        shm: Format::Xrgb8888,
        alpha: false,
        deep: false,
    },
    PixelFormat {
        fourcc: fourcc(b"AR24"),
        video: VideoFormat::BGRA,
        shm: Format::Argb8888,
        alpha: true,
        deep: false,
    },
    PixelFormat {
        fourcc: fourcc(b"XB24"),
        video: VideoFormat::RGBx,
        shm: Format::Xbgr8888,
        alpha: false,
        deep: false,
    },
    PixelFormat {
        fourcc: fourcc(b"AB24"),
        video: VideoFormat::RGBA,
        shm: Format::Abgr8888,
        alpha: true,
        deep: false,
    },
    PixelFormat {
        fourcc: fourcc(b"XR30"),
        video: VideoFormat::xRGB_210LE,
        shm: Format::Xrgb2101010,
        alpha: false,
        deep: true,
    },
    PixelFormat {
        fourcc: fourcc(b"XB30"),
        video: VideoFormat::xBGR_210LE,
        shm: Format::Xbgr2101010,
        alpha: false,
        deep: true,
    },
    PixelFormat {
        fourcc: fourcc(b"AR30"),
        video: VideoFormat::ARGB_210LE,
        shm: Format::Argb2101010,
        alpha: true,
        deep: true,
    },
    PixelFormat {
        fourcc: fourcc(b"AB30"),
        video: VideoFormat::ABGR_210LE,
        shm: Format::Abgr2101010,
        alpha: true,
        deep: true,
    },
];

/// The layout with DRM fourcc `fourcc`.
pub fn by_fourcc(fourcc: u32) -> Option<&'static PixelFormat> {
    FORMATS.iter().find(|format| format.fourcc == fourcc)
}

/// The layout PipeWire calls `video`.
pub fn by_video(video: VideoFormat) -> Option<&'static PixelFormat> {
    FORMATS.iter().find(|format| format.video == video)
}

/// The layout of `wl_shm` format `shm`.
pub fn by_shm(shm: Format) -> Option<&'static PixelFormat> {
    FORMATS.iter().find(|format| format.shm == shm)
}

/// The layouts to offer for shm buffers under `constraints`: those of `preference` (a
/// `capture::shm` order) Skarn accepts, in that order.
pub fn shm_formats(constraints: &Constraints, preference: &[Format]) -> Vec<&'static PixelFormat> {
    preference
        .iter()
        .filter(|format| constraints.offers_shm(**format))
        .filter_map(|format| by_shm(*format))
        .filter(|format| format.shm_capable())
        .collect()
}

/// The order to offer layouts in as dma-bufs: the 8-bit ones of `preference` (a `capture::shm`
/// order), then the 10-bit ones, with alpha first when `preference` puts alpha first.
pub fn dmabuf_order(preference: &[Format]) -> Vec<&'static PixelFormat> {
    let mut order: Vec<&'static PixelFormat> = preference.iter().filter_map(|format| by_shm(*format)).collect();
    let alpha_first = order.first().is_some_and(|format| format.alpha);
    let mut deep: Vec<&'static PixelFormat> = FORMATS.iter().filter(|format| format.deep).collect();
    // Stable: the table's order among the opaque ones and among those with alpha.
    deep.sort_by_key(|format| format.alpha != alpha_first);
    order.extend(deep);
    order
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::capture::shm::{ALPHA_FIRST, OPAQUE_FIRST};

    /// Every spelling finds exactly one layout, and the same one.
    #[test]
    fn the_table_is_a_bijection() {
        let fourccs: HashSet<u32> = FORMATS.iter().map(|format| format.fourcc).collect();
        let videos: HashSet<u32> = FORMATS.iter().map(|format| format.video.as_raw()).collect();
        let shms: HashSet<u32> = FORMATS.iter().map(PixelFormat::shm_code).collect();
        assert_eq!([fourccs.len(), videos.len(), shms.len()], [FORMATS.len(); 3]);
        for format in &FORMATS {
            assert_eq!(by_fourcc(format.fourcc), Some(format));
            assert_eq!(by_video(format.video), Some(format));
            assert_eq!(by_shm(format.shm), Some(format));
        }
        assert_eq!(by_fourcc(fourcc(b"NV12")), None);
        assert_eq!(by_video(VideoFormat::I420), None);
        assert_eq!(by_shm(Format::Rgb565), None);
    }

    /// wl_shm's two special codes and the fourccs the other codes are.
    #[test]
    fn shm_codes_are_fourccs_but_for_argb_and_xrgb() {
        let xrgb = by_shm(Format::Xrgb8888).unwrap();
        assert_eq!(
            (xrgb.shm_code(), xrgb.name(), xrgb.video),
            (1, "XR24".into(), VideoFormat::BGRx)
        );
        let argb = by_shm(Format::Argb8888).unwrap();
        assert_eq!(
            (argb.shm_code(), argb.name(), argb.video),
            (0, "AR24".into(), VideoFormat::BGRA)
        );
        for format in FORMATS.iter().filter(|format| format.shm_code() > 1) {
            assert_eq!(format.shm_code(), format.fourcc, "{}", format.name());
        }
        // The fourcc is a little-endian word, the SPA format the bytes in memory.
        assert_eq!(by_fourcc(fourcc(b"XB24")).unwrap().video, VideoFormat::RGBx);
        assert_eq!(by_fourcc(fourcc(b"AB24")).unwrap().video, VideoFormat::RGBA);
        assert_eq!(by_fourcc(fourcc(b"AR30")).unwrap().video, VideoFormat::ARGB_210LE);
    }

    #[test]
    fn eight_bit_layouts_come_first_and_alone_go_through_shm() {
        let first_deep = FORMATS.iter().position(|format| format.deep).unwrap();
        assert!(FORMATS[first_deep..].iter().all(|format| format.deep));
        assert_eq!(first_deep, 4);
        for order in [OPAQUE_FIRST, ALPHA_FIRST] {
            assert!(
                order
                    .iter()
                    .all(|shm| by_shm(*shm).is_some_and(PixelFormat::shm_capable))
            );
        }
        assert_eq!(
            FORMATS.iter().filter(|format| format.alpha).count(),
            4,
            "BGRA, RGBA and the two 10-bit ones with alpha"
        );
    }

    /// dma-bufs in the same order as shm, then the 10-bit layouts, alpha first for a window.
    #[test]
    fn dmabuf_offers_put_ten_bits_last() {
        let videos =
            |preference| -> Vec<VideoFormat> { dmabuf_order(preference).iter().map(|format| format.video).collect() };
        assert_eq!(
            videos(OPAQUE_FIRST),
            [
                VideoFormat::BGRx,
                VideoFormat::RGBx,
                VideoFormat::BGRA,
                VideoFormat::RGBA,
                VideoFormat::xRGB_210LE,
                VideoFormat::xBGR_210LE,
                VideoFormat::ARGB_210LE,
                VideoFormat::ABGR_210LE,
            ]
        );
        assert_eq!(
            videos(ALPHA_FIRST)[3..],
            [
                VideoFormat::RGBx,
                VideoFormat::ARGB_210LE,
                VideoFormat::ABGR_210LE,
                VideoFormat::xRGB_210LE,
                VideoFormat::xBGR_210LE,
            ]
        );
        assert_eq!(videos(ALPHA_FIRST)[0], VideoFormat::BGRA);
    }

    #[test]
    fn shm_offers_follow_the_preference_and_the_constraints() {
        let constraints = Constraints {
            size: (64, 32),
            shm_formats: [
                Format::Xrgb8888,
                Format::Argb8888,
                Format::Abgr8888,
                Format::Xrgb2101010,
                Format::Rgb565,
            ]
            .map(u32::from)
            .to_vec(),
            dmabuf_device: None,
            dmabuf_formats: Vec::new(),
        };
        let videos = |preference| -> Vec<VideoFormat> {
            shm_formats(&constraints, preference)
                .iter()
                .map(|format| format.video)
                .collect()
        };
        assert_eq!(
            videos(OPAQUE_FIRST),
            [VideoFormat::BGRx, VideoFormat::BGRA, VideoFormat::RGBA]
        );
        assert_eq!(
            videos(ALPHA_FIRST),
            [VideoFormat::BGRA, VideoFormat::RGBA, VideoFormat::BGRx]
        );
        // A 10-bit layout never goes through shm, even when named in the preference.
        assert_eq!(videos(&[Format::Xrgb2101010, Format::Xrgb8888]), [VideoFormat::BGRx]);
        let none = Constraints {
            shm_formats: vec![Format::Rgb565.into()],
            ..constraints.clone()
        };
        assert!(shm_formats(&none, OPAQUE_FIRST).is_empty());
    }
}
