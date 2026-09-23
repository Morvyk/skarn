//! Buffer constraints: what the buffers of a capture session must be.
//!
//! The compositor sends them as a batch, `buffer_size`, the `shm_format`s, `dmabuf_device`, the
//! `dmabuf_format`s, closed by `done`, once when the session is created and again whenever they
//! change (a mode or scale change, a resized window). Nothing of a batch counts before its
//! `done`, and each batch replaces the last one entirely: a format missing from the new batch
//! is withdrawn. [`ConstraintsBuilder`] collects the events, [`Constraints`] is a complete batch.
//!
//! Skarn sends the dma-buf device as a `dev_t` in native byte order and never
//! `DRM_FORMAT_MOD_INVALID` among the modifiers; whatever breaks that is dropped with a warning
//! rather than trusted.

use std::fmt;

use wayland_client::WEnum;
use wayland_client::protocol::wl_shm::Format;

use super::shm::{fourcc_name, shm_name};

/// `DRM_FORMAT_MOD_INVALID`: "no explicit modifier", which a capture buffer can never be.
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// One dma-buf format the compositor accepts, with its modifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DmabufFormat {
    pub fourcc: u32,
    pub modifiers: Vec<u64>,
}

/// A complete batch of buffer constraints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constraints {
    /// Every buffer must have exactly this width and height.
    pub size: (u32, u32),
    /// `wl_shm` format codes, in the order they came.
    pub shm_formats: Vec<u32>,
    /// The device dma-bufs must be allocated on, as a `dev_t`.
    pub dmabuf_device: Option<u64>,
    /// The dma-buf formats, in the order they came.
    pub dmabuf_formats: Vec<DmabufFormat>,
}

impl Constraints {
    /// Whether shm buffers in `format` are accepted.
    pub fn offers_shm(&self, format: Format) -> bool {
        self.shm_formats.contains(&format.into())
    }

    /// The first of `preference` the compositor accepts for shm buffers.
    pub fn shm_format(&self, preference: &[Format]) -> Option<Format> {
        preference.iter().copied().find(|format| self.offers_shm(*format))
    }

    /// The modifiers the compositor accepts for dma-bufs of `fourcc`, in the order they came.
    pub fn dmabuf_modifiers(&self, fourcc: u32) -> &[u64] {
        self.dmabuf_formats
            .iter()
            .find(|format| format.fourcc == fourcc)
            .map_or(&[], |format| &format.modifiers)
    }

    /// Whether dma-bufs of `fourcc` with `modifier`, allocated on the device `dev`, are accepted.
    pub fn offers_dmabuf(&self, dev: u64, fourcc: u32, modifier: u64) -> bool {
        self.dmabuf_device == Some(dev) && self.dmabuf_modifiers(fourcc).contains(&modifier)
    }
}

/// On one line, for the log and the debug tools.
impl fmt::Display for Constraints {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (width, height) = self.size;
        write!(f, "{width}x{height}; shm")?;
        if self.shm_formats.is_empty() {
            f.write_str(" none")?;
        }
        for code in &self.shm_formats {
            write!(f, " {}", shm_name(*code))?;
        }
        f.write_str("; dma-buf")?;
        match self.dmabuf_device {
            Some(device) => write!(f, " on {}:{}", device_major(device), device_minor(device))?,
            None if self.dmabuf_formats.is_empty() => f.write_str(" none")?,
            None => f.write_str(" without a device")?,
        }
        for format in &self.dmabuf_formats {
            let count = format.modifiers.len();
            let plural = if count == 1 { "" } else { "s" };
            write!(f, " {} ({count} modifier{plural})", fourcc_name(format.fourcc))?;
        }
        Ok(())
    }
}

/// The major number of a Linux `dev_t` (glibc's encoding).
pub fn device_major(device: u64) -> u64 {
    ((device >> 32) & 0xffff_f000) | ((device >> 8) & 0x0000_0fff)
}

/// The minor number of a Linux `dev_t` (glibc's encoding).
pub fn device_minor(device: u64) -> u64 {
    ((device >> 12) & 0xffff_ff00) | (device & 0x0000_00ff)
}

/// The batch the compositor is sending.
#[derive(Debug, Default)]
pub struct ConstraintsBuilder {
    size: Option<(u32, u32)>,
    shm_formats: Vec<u32>,
    dmabuf_device: Option<u64>,
    dmabuf_formats: Vec<DmabufFormat>,
}

impl ConstraintsBuilder {
    /// `buffer_size`.
    pub fn buffer_size(&mut self, width: u32, height: u32) {
        self.size = Some((width, height));
    }

    /// `shm_format`.
    pub fn shm_format(&mut self, format: WEnum<Format>) {
        let code = match format {
            WEnum::Value(format) => format.into(),
            WEnum::Unknown(code) => code,
        };
        if !self.shm_formats.contains(&code) {
            self.shm_formats.push(code);
        }
    }

    /// `dmabuf_device`: a `dev_t` in native byte order.
    pub fn dmabuf_device(&mut self, device: &[u8]) {
        match <[u8; 8]>::try_from(device) {
            Ok(bytes) => self.dmabuf_device = Some(u64::from_ne_bytes(bytes)),
            Err(_) => tracing::warn!(
                "dmabuf_device carries {} bytes, not an 8-byte dev_t: ignoring it",
                device.len()
            ),
        }
    }

    /// `dmabuf_format`: the fourcc and its modifiers as native-endian 64-bit integers.
    pub fn dmabuf_format(&mut self, fourcc: u32, modifiers: &[u8]) {
        let name = fourcc_name(fourcc);
        if !modifiers.len().is_multiple_of(8) {
            tracing::warn!(
                "dmabuf_format {name} carries {} bytes of modifiers, not a multiple of 8: ignoring it",
                modifiers.len()
            );
            return;
        }
        let mut list: Vec<u64> = modifiers
            .chunks_exact(8)
            .map(|chunk| u64::from_ne_bytes(chunk.try_into().expect("8-byte chunks")))
            .collect();
        if list.contains(&MOD_INVALID) {
            tracing::warn!("dmabuf_format {name} includes DRM_FORMAT_MOD_INVALID: ignoring that modifier");
            list.retain(|modifier| *modifier != MOD_INVALID);
        }
        if list.is_empty() {
            return;
        }
        match self.dmabuf_formats.iter_mut().find(|format| format.fourcc == fourcc) {
            Some(format) => {
                for modifier in list {
                    if !format.modifiers.contains(&modifier) {
                        format.modifiers.push(modifier);
                    }
                }
            }
            None => self.dmabuf_formats.push(DmabufFormat {
                fourcc,
                modifiers: list,
            }),
        }
    }

    /// `done`: the batch is complete. Returns it, or why it cannot be used, and starts the
    /// next one empty.
    pub fn done(&mut self) -> Result<Constraints, String> {
        let batch = std::mem::take(self);
        let size = match batch.size {
            Some((width, height)) if width > 0 && height > 0 => (width, height),
            Some((width, height)) => return Err(format!("the constraints give buffer_size {width}x{height}")),
            None => return Err("the constraints have no buffer_size".into()),
        };
        if batch.dmabuf_device.is_none() && !batch.dmabuf_formats.is_empty() {
            tracing::warn!("the constraints have dma-buf formats but no dmabuf_device");
        }
        Ok(Constraints {
            size,
            shm_formats: batch.shm_formats,
            dmabuf_device: batch.dmabuf_device,
            dmabuf_formats: batch.dmabuf_formats,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::shm::{ALPHA_FIRST, OPAQUE_FIRST};

    /// `/dev/dri/renderD128`: major 226, minor 128.
    const RENDER_NODE: u64 = (226 << 8) | 128;
    const XR24: u32 = u32::from_le_bytes(*b"XR24");
    const AR24: u32 = u32::from_le_bytes(*b"AR24");
    const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6014;

    fn modifiers(list: &[u64]) -> Vec<u8> {
        list.iter().flat_map(|modifier| modifier.to_ne_bytes()).collect()
    }

    /// Skarn's batch for a 1920x1080 output with a render node.
    fn skarn_batch(builder: &mut ConstraintsBuilder) {
        builder.buffer_size(1920, 1080);
        for format in [Format::Xrgb8888, Format::Argb8888, Format::Xbgr8888, Format::Abgr8888] {
            builder.shm_format(WEnum::Value(format));
        }
        builder.dmabuf_device(&RENDER_NODE.to_ne_bytes());
        builder.dmabuf_format(XR24, &modifiers(&[0, BLOCK_LINEAR]));
        builder.dmabuf_format(AR24, &modifiers(&[0]));
    }

    #[test]
    fn a_batch_counts_at_done_and_the_next_starts_empty() {
        let mut builder = ConstraintsBuilder::default();
        skarn_batch(&mut builder);
        let constraints = builder.done().unwrap();
        assert_eq!(constraints.size, (1920, 1080));
        assert_eq!(
            constraints.shm_formats,
            [Format::Xrgb8888, Format::Argb8888, Format::Xbgr8888, Format::Abgr8888].map(u32::from)
        );
        assert_eq!(constraints.dmabuf_device, Some(RENDER_NODE));
        assert_eq!(
            constraints.dmabuf_formats,
            [
                DmabufFormat {
                    fourcc: XR24,
                    modifiers: vec![0, BLOCK_LINEAR]
                },
                DmabufFormat {
                    fourcc: AR24,
                    modifiers: vec![0]
                },
            ]
        );

        // A new batch replaces the old one entirely: what it leaves out is withdrawn.
        builder.buffer_size(1280, 720);
        builder.shm_format(WEnum::Value(Format::Argb8888));
        let next = builder.done().unwrap();
        assert_eq!(
            next,
            Constraints {
                size: (1280, 720),
                shm_formats: vec![Format::Argb8888.into()],
                dmabuf_device: None,
                dmabuf_formats: Vec::new(),
            }
        );
        // Nothing is left over for a third.
        assert!(builder.done().is_err());
    }

    #[test]
    fn a_batch_without_a_usable_size_is_refused() {
        let mut builder = ConstraintsBuilder::default();
        builder.shm_format(WEnum::Value(Format::Xrgb8888));
        assert_eq!(builder.done(), Err("the constraints have no buffer_size".into()));
        builder.buffer_size(0, 1080);
        assert_eq!(builder.done(), Err("the constraints give buffer_size 0x1080".into()));
    }

    #[test]
    fn broken_dmabuf_events_are_dropped() {
        let mut builder = ConstraintsBuilder::default();
        builder.buffer_size(64, 64);
        builder.dmabuf_device(&[1, 2, 3]);
        builder.dmabuf_format(XR24, &[0; 12]);
        builder.dmabuf_format(AR24, &modifiers(&[MOD_INVALID]));
        builder.dmabuf_format(XR24, &modifiers(&[MOD_INVALID, BLOCK_LINEAR]));
        builder.dmabuf_format(XR24, &modifiers(&[0, BLOCK_LINEAR]));
        builder.shm_format(WEnum::Unknown(0x3033_5258));
        builder.shm_format(WEnum::Unknown(0x3033_5258));
        let constraints = builder.done().unwrap();
        assert_eq!(constraints.dmabuf_device, None);
        assert_eq!(
            constraints.dmabuf_formats,
            [DmabufFormat {
                fourcc: XR24,
                modifiers: vec![BLOCK_LINEAR, 0]
            }],
            "INVALID and broken arrays dropped, repeats merged"
        );
        assert_eq!(constraints.shm_formats, [0x3033_5258], "unknown codes kept, once");
    }

    #[test]
    fn formats_follow_the_preference_and_the_offer() {
        let mut builder = ConstraintsBuilder::default();
        skarn_batch(&mut builder);
        let constraints = builder.done().unwrap();
        assert_eq!(constraints.shm_format(OPAQUE_FIRST), Some(Format::Xrgb8888));
        assert_eq!(constraints.shm_format(ALPHA_FIRST), Some(Format::Argb8888));
        assert_eq!(constraints.dmabuf_modifiers(XR24), [0, BLOCK_LINEAR]);
        assert_eq!(constraints.dmabuf_modifiers(u32::from_le_bytes(*b"XB24")), [0_u64; 0]);
        assert!(constraints.offers_dmabuf(RENDER_NODE, XR24, BLOCK_LINEAR));
        assert!(
            !constraints.offers_dmabuf(RENDER_NODE, AR24, BLOCK_LINEAR),
            "not for that layout"
        );
        assert!(!constraints.offers_dmabuf(RENDER_NODE + 1, XR24, 0), "another device");

        let only_abgr = Constraints {
            shm_formats: vec![Format::Abgr8888.into(), Format::Rgb565.into()],
            ..constraints.clone()
        };
        assert_eq!(only_abgr.shm_format(OPAQUE_FIRST), Some(Format::Abgr8888));
        let none = Constraints {
            shm_formats: vec![Format::Rgb565.into()],
            ..constraints
        };
        assert_eq!(none.shm_format(OPAQUE_FIRST), None);
    }

    #[test]
    fn constraints_print_on_one_line() {
        let mut builder = ConstraintsBuilder::default();
        skarn_batch(&mut builder);
        assert_eq!(
            builder.done().unwrap().to_string(),
            "1920x1080; shm XR24 AR24 XB24 AB24; dma-buf on 226:128 XR24 (2 modifiers) AR24 (1 modifier)"
        );
        builder.buffer_size(8, 8);
        assert_eq!(builder.done().unwrap().to_string(), "8x8; shm none; dma-buf none");
        // Minors past 255 and majors past 4095 are split across the dev_t.
        assert_eq!(device_major(0x0000_1000_0000_0000 | (226 << 8)), 4096 + 226);
        assert_eq!(device_minor(0x0000_0000_0120_0003), 0x1203);
    }
}
