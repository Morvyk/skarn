//! HDR output modes: the per-output colour bookkeeping ([`OutputColor`]) and the KMS side of
//! switching an output between SDR and HDR.
//!
//! Switching an output (see `docs/HDR.md`, "Output modes"):
//!
//! 1. [`Skarn::request_color_state`] records the wanted [`OutputColorState`]. If a page flip is
//!    in flight the request is parked in [`OutputColor::pending`] and applied by the vblank
//!    handler right after `frame_submitted`; otherwise it is applied at once.
//! 2. [`Skarn::apply_color_state`] changes the swapchain format through
//!    `DrmCompositor::set_format` (HDR prefers `ABGR2101010` on NVIDIA outputs with VRR support,
//!    otherwise `ABGR16161616F`, with fallbacks; the format chosen at initialisation for SDR), commits the
//!    connector properties `Colorspace` and `HDR_OUTPUT_METADATA` with a blocking atomic commit
//!    that allows a modeset, resets the compositor's buffers and state so the next frame is a
//!    full one, and tells the colour-management protocol about the change. A failure of the
//!    connector commit reverts the swapchain format; a failed target is remembered in
//!    [`OutputColor::failed`] so the content-driven paths do not retry it every frame. While the
//!    session is paused (the device is inactive or another master holds it) nothing can be
//!    committed: such a request is parked in `pending` instead of being marked as failed and is
//!    retried on activation.
//! 3. [`Skarn::reapply_output_color`] runs after the session was re-activated: it forgets the
//!    failure memory, retries the parked request (or whatever the mode wants now) and restores
//!    the connector properties of the outputs that keep their state (another DRM master may
//!    have changed them); `OutputColor::reapply` does the same check after a device reset, once
//!    a frame has been presented again.
//! 4. [`Skarn::fall_back_to_sdr`] is the escape hatch when the driver accepts the HDR
//!    configuration in `TEST_ONLY` commits but rejects the real ones: after
//!    [`HDR_FALLBACK_ERRORS`](super::surface::HDR_FALLBACK_ERRORS) consecutive failed frames the
//!    output goes back to SDR and the HDR state is remembered as failed until a config reload,
//!    `toggle-hdr` or the next session activation retries it explicitly.
//!
//! A headless output (`skarn --headless --output NAME=WxH,hdr`, 04 §4.2) switches the same way
//! without the KMS parts: step 2 replaces its offscreen target by one in the new format
//! ([`HEADLESS_HDR_FORMATS`] or the SDR format again), and there are no connector properties to
//! commit, re-apply or fall back from.
//!
//! `hdr = "auto"` is driven by [`Skarn::update_auto_hdr`], called after every render with the
//! knowledge whether an HDR surface was visible: HDR is requested as soon as one is, SDR is
//! requested by a timer [`OutputConfig::auto_hdr_timeout`] seconds after the last one went away.
//! The decision itself is [`content_decision`]. While the screenshot tool shows a frozen picture
//! of an output, [`OutputColor::hold`] suspends every content-driven change (the switch, its
//! timer, adopted metadata) until [`Skarn::set_color_hold`] releases it; explicit changes
//! (`toggle-hdr`, a config reload, hotplug) are not held.
//!
//! Content metadata: the mastering display / light levels of fullscreen HDR content are
//! adopted into [`OutputColor::content_metadata`] and describe the picture for as long as that
//! content is what the output shows. Once it is not (the window closed, went behind another, or
//! other content took the output), the metadata is kept for [`OutputConfig::auto_hdr_timeout`]
//! seconds more, so that looking away from a game for a moment costs nothing, and then the
//! display's own values are sent again ([`OutputColor::expire_content_metadata`]): a display
//! that maps tones by what it is told must not go on mapping the desktop, or the next game, by
//! what the last one said. Only a change of the encoded blob is committed, and content-driven
//! changes closer than [`METADATA_COALESCE`] to the previous one are deferred by a timer, so a
//! client updating its metadata on every commit cannot start a modeset storm.
//!
//! The `HDR_OUTPUT_METADATA` blob mirrors `struct hdr_output_metadata` from `<linux/hdmi.h>`
//! (32 bytes: a `u32` descriptor type followed by the 26-byte `hdr_metadata_infoframe` and two
//! padding bytes); [`HdrOutputMetadata`] documents the layout and [`HdrOutputMetadata::to_blob`]
//! serialises it byte by byte so no padding is ever uninitialised.

use std::{
    fmt, io,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::{format::FormatSet, Fourcc, Modifier},
        drm::{DrmDeviceFd, DrmNode},
    },
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        drm::control::{atomic::AtomicModeReq, connector, crtc, property, AtomicCommitFlags, Device as ControlDevice},
    },
};
use tracing::{debug, error, info, warn};

use super::{
    scanner::HdrCapabilities,
    sink::HEADLESS_HDR_FORMATS,
    surface::{classify_frame_error, SkarnFrameError},
};
use crate::{
    color::{ColorMode, HdrToSdr, ImageDescription, MasteringDisplay, OutputColorState, Primaries, SdrTransfer},
    config::OutputConfig,
    state::Skarn,
};

/// `HDMI_EOTF_SMPTE_ST2084` (`<linux/hdmi.h>`): the PQ EOTF.
pub const HDMI_EOTF_SMPTE_ST2084: u8 = 2;
/// `HDMI_STATIC_METADATA_TYPE1` (`<linux/hdmi.h>`): CTA-861.3 static metadata type 1.
pub const HDMI_STATIC_METADATA_TYPE1: u32 = 0;
/// `sizeof(struct hdr_metadata_infoframe)`.
pub const HDR_METADATA_INFOFRAME_SIZE: usize = 26;
/// `sizeof(struct hdr_output_metadata)`: the `u32` descriptor type, the infoframe and two
/// bytes of tail padding (the struct is 4-byte aligned).
pub const HDR_OUTPUT_METADATA_SIZE: usize = 32;

/// Maximum luminance assumed when neither the EDID nor the configuration give one, cd/m².
pub const DEFAULT_MAX_LUMINANCE: f32 = 1000.0;
/// Minimum luminance assumed when neither the EDID nor the configuration give one, cd/m².
pub const DEFAULT_MIN_LUMINANCE: f32 = 0.005;

/// Minimum interval between two content-driven `HDR_OUTPUT_METADATA` commits (each one is a
/// modeset); faster changes are coalesced by a timer.
pub const METADATA_COALESCE: Duration = Duration::from_secs(1);

/// The serialised `HDR_OUTPUT_METADATA` blob.
pub type HdrOutputMetadataBlob = [u8; HDR_OUTPUT_METADATA_SIZE];

/// `struct hdr_metadata_infoframe` (`<linux/hdmi.h>` / `drm_mode.h`), CTA-861.3 static
/// metadata type 1. Chromaticities are in units of 0.00002 (`0xC350` = 1.0), luminances in
/// cd/m² except the minimum, which is in units of 0.0001 cd/m².
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrMetadataInfoframe {
    /// `HDMI_EOTF_*`.
    pub eotf: u8,
    /// `HDMI_STATIC_METADATA_TYPE1`.
    pub metadata_type: u8,
    /// Mastering display primaries, `[x, y]` for red, green and blue.
    pub display_primaries: [[u16; 2]; 3],
    /// Mastering display white point `[x, y]`.
    pub white_point: [u16; 2],
    /// Maximum mastering display luminance, cd/m².
    pub max_display_mastering_luminance: u16,
    /// Minimum mastering display luminance, 0.0001 cd/m².
    pub min_display_mastering_luminance: u16,
    /// Maximum content light level, cd/m² (0 = unknown).
    pub max_cll: u16,
    /// Maximum frame-average light level, cd/m² (0 = unknown).
    pub max_fall: u16,
}

/// `struct hdr_output_metadata`: what the `HDR_OUTPUT_METADATA` connector property blob holds.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrOutputMetadata {
    /// `HDMI_STATIC_METADATA_TYPE1`.
    pub metadata_type: u32,
    /// The infoframe (the only member of the kernel's union).
    pub hdmi_metadata_type1: HdrMetadataInfoframe,
}

// The layout was verified against the headers on the target machine (see the module docs).
const _: () = assert!(std::mem::size_of::<HdrMetadataInfoframe>() == HDR_METADATA_INFOFRAME_SIZE);
const _: () = assert!(std::mem::size_of::<HdrOutputMetadata>() == HDR_OUTPUT_METADATA_SIZE);
const _: () = assert!(std::mem::offset_of!(HdrOutputMetadata, hdmi_metadata_type1) == 4);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, display_primaries) == 2);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, white_point) == 14);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, max_display_mastering_luminance) == 18);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, min_display_mastering_luminance) == 20);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, max_cll) == 22);
const _: () = assert!(std::mem::offset_of!(HdrMetadataInfoframe, max_fall) == 24);

/// Encodes a CIE xy coordinate in units of 0.00002.
fn encode_chromaticity(value: f32) -> u16 {
    (value * 50_000.0).round().clamp(0.0, 50_000.0) as u16
}

/// Decodes a CIE xy coordinate from units of 0.00002.
fn decode_chromaticity(value: u16) -> f32 {
    value as f32 / 50_000.0
}

/// Encodes a luminance in cd/m² into an unsigned 16-bit field.
fn encode_luminance(value: f32) -> u16 {
    value.round().clamp(0.0, u16::MAX as f32) as u16
}

/// Encodes the minimum mastering luminance in units of 0.0001 cd/m².
fn encode_min_luminance(value: f32) -> u16 {
    (value * 10_000.0).round().clamp(0.0, u16::MAX as f32) as u16
}

impl HdrOutputMetadata {
    /// The metadata describing an HDR output state: EOTF PQ, the mastering display from the
    /// state's description (primaries, min/max luminance) and its content light levels.
    pub fn from_state(state: &OutputColorState) -> Self {
        let description = &state.description;
        let (primaries, min_luminance, max_luminance) = match description.mastering {
            Some(mastering) => (mastering.primaries, mastering.min_luminance, mastering.max_luminance),
            None => (Primaries::BT2020, description.luminance.min, description.luminance.max),
        };
        let xy = |c: crate::color::Chromaticity| [encode_chromaticity(c.x), encode_chromaticity(c.y)];
        HdrOutputMetadata {
            metadata_type: HDMI_STATIC_METADATA_TYPE1,
            hdmi_metadata_type1: HdrMetadataInfoframe {
                eotf: HDMI_EOTF_SMPTE_ST2084,
                metadata_type: HDMI_STATIC_METADATA_TYPE1 as u8,
                display_primaries: [xy(primaries.red), xy(primaries.green), xy(primaries.blue)],
                white_point: xy(primaries.white),
                max_display_mastering_luminance: encode_luminance(max_luminance),
                min_display_mastering_luminance: encode_min_luminance(min_luminance),
                max_cll: description.max_cll.map(encode_luminance).unwrap_or(0),
                max_fall: description.max_fall.map(encode_luminance).unwrap_or(0),
            },
        }
    }

    /// Serialises the metadata exactly like the C struct (native endianness, zero padding).
    pub fn to_blob(self) -> HdrOutputMetadataBlob {
        let frame = &self.hdmi_metadata_type1;
        let mut blob = [0u8; HDR_OUTPUT_METADATA_SIZE];
        blob[0..4].copy_from_slice(&self.metadata_type.to_ne_bytes());
        blob[4] = frame.eotf;
        blob[5] = frame.metadata_type;
        let mut offset = 6;
        let mut put = |value: u16| {
            blob[offset..offset + 2].copy_from_slice(&value.to_ne_bytes());
            offset += 2;
        };
        for [x, y] in frame.display_primaries {
            put(x);
            put(y);
        }
        put(frame.white_point[0]);
        put(frame.white_point[1]);
        put(frame.max_display_mastering_luminance);
        put(frame.min_display_mastering_luminance);
        put(frame.max_cll);
        put(frame.max_fall);
        blob
    }

    /// Parses a blob read back from the kernel (`None` if it has the wrong size).
    pub fn from_blob(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HDR_OUTPUT_METADATA_SIZE {
            return None;
        }
        let u16_at = |offset: usize| u16::from_ne_bytes([bytes[offset], bytes[offset + 1]]);
        Some(HdrOutputMetadata {
            metadata_type: u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            hdmi_metadata_type1: HdrMetadataInfoframe {
                eotf: bytes[4],
                metadata_type: bytes[5],
                display_primaries: [
                    [u16_at(6), u16_at(8)],
                    [u16_at(10), u16_at(12)],
                    [u16_at(14), u16_at(16)],
                ],
                white_point: [u16_at(18), u16_at(20)],
                max_display_mastering_luminance: u16_at(22),
                min_display_mastering_luminance: u16_at(24),
                max_cll: u16_at(26),
                max_fall: u16_at(28),
            },
        })
    }
}

impl fmt::Display for HdrOutputMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let frame = &self.hdmi_metadata_type1;
        let p = frame.display_primaries;
        write!(
            f,
            "eotf {} type {} primaries R({:.4},{:.4}) G({:.4},{:.4}) B({:.4},{:.4}) W({:.4},{:.4}) luminance {}-{} cd/m² (min in 0.0001) max_cll {} max_fall {}",
            frame.eotf,
            frame.metadata_type,
            decode_chromaticity(p[0][0]),
            decode_chromaticity(p[0][1]),
            decode_chromaticity(p[1][0]),
            decode_chromaticity(p[1][1]),
            decode_chromaticity(p[2][0]),
            decode_chromaticity(p[2][1]),
            decode_chromaticity(frame.white_point[0]),
            decode_chromaticity(frame.white_point[1]),
            frame.min_display_mastering_luminance,
            frame.max_display_mastering_luminance,
            frame.max_cll,
            frame.max_fall
        )
    }
}

/// The connector properties needed for HDR, looked up by name once per connector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectorColorProps {
    colorspace: property::Handle,
    /// Enum value named `Default`.
    colorspace_default: u64,
    /// Enum value named `BT2020_RGB`.
    colorspace_bt2020_rgb: u64,
    hdr_output_metadata: property::Handle,
}

impl ConnectorColorProps {
    /// Finds `Colorspace` (with its `Default` and `BT2020_RGB` values) and `HDR_OUTPUT_METADATA`
    /// on `connector`; `None` when any of them is missing.
    pub fn query(device: &impl ControlDevice, connector: connector::Handle) -> Option<Self> {
        let props = device.get_properties(connector).ok()?;
        let mut colorspace = None;
        let mut hdr_output_metadata = None;
        for (handle, _) in props.iter() {
            let Ok(info) = device.get_property(*handle) else {
                continue;
            };
            match info.name().to_str() {
                Ok("Colorspace") => {
                    if let property::ValueType::Enum(values) = info.value_type() {
                        let (_, enums) = values.values();
                        let find = |name: &str| {
                            enums
                                .iter()
                                .find(|value| value.name().to_str() == Ok(name))
                                .map(|value| value.value())
                        };
                        if let (Some(default), Some(bt2020)) = (find("Default"), find("BT2020_RGB")) {
                            colorspace = Some((*handle, default, bt2020));
                        } else {
                            debug!("Colorspace property lacks the Default or BT2020_RGB value");
                        }
                    }
                }
                Ok("HDR_OUTPUT_METADATA") => {
                    if matches!(info.value_type(), property::ValueType::Blob) {
                        hdr_output_metadata = Some(*handle);
                    }
                }
                _ => {}
            }
        }
        let (colorspace, colorspace_default, colorspace_bt2020_rgb) = colorspace?;
        Some(ConnectorColorProps {
            colorspace,
            colorspace_default,
            colorspace_bt2020_rgb,
            hdr_output_metadata: hdr_output_metadata?,
        })
    }

    /// Builds a test-only [`ConnectorColorProps`] (unit tests of the mode logic).
    #[cfg(test)]
    pub fn fake() -> Self {
        let handle = |id: u32| property::Handle::from(std::num::NonZeroU32::new(id).expect("non-zero"));
        ConnectorColorProps {
            colorspace: handle(1),
            colorspace_default: 0,
            colorspace_bt2020_rgb: 9,
            hdr_output_metadata: handle(2),
        }
    }

    /// The current `(Colorspace, HDR_OUTPUT_METADATA blob id)` values of `connector`.
    pub fn current_values(&self, device: &impl ControlDevice, connector: connector::Handle) -> Option<(u64, u64)> {
        let props = device.get_properties(connector).ok()?;
        let mut colorspace = None;
        let mut blob = None;
        for (handle, value) in props.iter() {
            if *handle == self.colorspace {
                colorspace = Some(*value);
            } else if *handle == self.hdr_output_metadata {
                blob = Some(*value);
            }
        }
        Some((colorspace?, blob?))
    }

    /// Whether the connector already carries `target` (`None` = SDR, `Some` = the HDR blob).
    pub fn matches(&self, device: &impl ControlDevice, connector: connector::Handle, target: Option<&HdrOutputMetadataBlob>) -> bool {
        let Some((colorspace, blob)) = self.current_values(device, connector) else {
            return false;
        };
        match target {
            None => colorspace == self.colorspace_default && blob == 0,
            Some(bytes) => {
                colorspace == self.colorspace_bt2020_rgb
                    && blob != 0
                    && device
                        .get_property_blob(blob)
                        .map(|current| current.as_slice() == bytes.as_slice())
                        .unwrap_or(false)
            }
        }
    }

    /// Commits `target` to the connector with a blocking atomic commit that allows a modeset
    /// (a colorspace / metadata change requires one). Returns the id of the blob the connector
    /// now references (HDR only); the caller owns it and destroys it when it is replaced.
    pub fn commit(
        &self,
        device: &DrmDeviceFd,
        connector: connector::Handle,
        target: Option<&HdrOutputMetadataBlob>,
    ) -> io::Result<Option<u64>> {
        let blob = match target {
            Some(bytes) => match device.create_property_blob(bytes)? {
                property::Value::Blob(id) if id != 0 => Some(id),
                _ => return Err(io::Error::other("the kernel returned an invalid HDR metadata blob id")),
            },
            None => None,
        };
        let colorspace = if blob.is_some() {
            self.colorspace_bt2020_rgb
        } else {
            self.colorspace_default
        };
        let mut request = AtomicModeReq::new();
        request.add_raw_property(connector.into(), self.colorspace, colorspace);
        request.add_raw_property(connector.into(), self.hdr_output_metadata, blob.unwrap_or(0));
        match device.atomic_commit(AtomicCommitFlags::ALLOW_MODESET, request) {
            Ok(()) => Ok(blob),
            Err(err) => {
                if let Some(id) = blob {
                    if let Err(destroy_err) = device.destroy_property_blob(id) {
                        debug!("failed to destroy the unused HDR metadata blob: {destroy_err}");
                    }
                }
                Err(err)
            }
        }
    }
}

/// Why an output's colour state changes (logged with every change).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorChangeReason {
    /// The configuration (startup, reload).
    Config,
    /// The `toggle-hdr` key binding.
    Toggle,
    /// `hdr = "auto"` reacting to HDR content appearing or disappearing.
    Auto,
    /// The metadata of the fullscreen HDR window changed.
    Content,
    /// The output was just connected.
    Hotplug,
    /// The session was re-activated or the device reset.
    Session,
    /// The driver kept rejecting frames in HDR: back to SDR (see [`Skarn::fall_back_to_sdr`]).
    Fallback,
}

impl fmt::Display for ColorChangeReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ColorChangeReason::Config => "config",
            ColorChangeReason::Toggle => "toggle",
            ColorChangeReason::Auto => "auto",
            ColorChangeReason::Content => "content",
            ColorChangeReason::Hotplug => "hotplug",
            ColorChangeReason::Session => "session",
            ColorChangeReason::Fallback => "fallback",
        })
    }
}

/// A colour state waiting for the in-flight page flip to complete.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PendingColorState {
    /// The state to apply.
    pub target: OutputColorState,
    /// Why it was requested.
    pub reason: ColorChangeReason,
}

/// The final display resolve of one output: what its whole composed picture is multiplied by
/// in linear light, after everything else and outside every capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Presentation {
    /// `brightness` of `[outputs]`.
    pub brightness: f32,
    /// The night light's gains on the three channels ([`crate::color::math::white_gains`]).
    pub tint: [f32; 3],
}

impl Presentation {
    /// Whether there is nothing to resolve: the picture goes out as it was composed, and may
    /// be scanned out directly.
    pub fn is_identity(&self) -> bool {
        self.brightness == 1.0 && self.tint == crate::color::math::NO_TINT
    }
}

/// The night light on one output ([`crate::night_light`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Night {
    /// The colour temperature the display's white is brought to, in kelvin.
    pub kelvin: f32,
    /// Whether real HDR content is warmed too. Without it the night light is off on the output
    /// for as long as it shows any, so that such content is exactly what its metadata says.
    pub over_hdr: bool,
}

/// Everything colour-related the backend keeps per output.
pub struct OutputColor {
    /// The configured mode (`hdr = "off" | "on" | "auto"`).
    pub mode: ColorMode,
    /// A mode set by `toggle-hdr`; overrides [`OutputColor::mode`] until the next config reload.
    pub override_mode: Option<ColorMode>,
    /// The state the output is in right now (what the renderer and KMS are configured for).
    pub state: OutputColorState,
    /// Whether HDR can be enabled: PQ and BT.2020 RGB in the EDID, the connector properties,
    /// FP16 on the primary plane and as a render target (and not disabled by `SKARN_DISABLE_HDR`).
    /// A headless output has neither connector nor planes: `,hdr` and FP16 as an offscreen
    /// target are enough ([`OutputColor::headless`]).
    pub hdr_capable: bool,
    /// The display's EDID capabilities.
    pub capabilities: HdrCapabilities,
    /// The display's chromaticities from the EDID (used as the mastering primaries).
    pub display_primaries: Option<Primaries>,
    /// Luminance of SDR white in HDR mode, cd/m².
    pub sdr_white: f32,
    /// Presentation only: excluded from colour descriptions and captures.
    pub brightness: f32,
    /// The night light while it is on; presentation only, as `brightness` is.
    pub night: Option<Night>,
    /// Curve used to decode SDR content in HDR mode.
    pub sdr_transfer: SdrTransfer,
    /// Saturation of SDR content in HDR mode (1.0: exact); never touches HDR content.
    pub sdr_saturation: f32,
    /// Config override of the display's maximum luminance.
    pub max_luminance: Option<f32>,
    /// Config override of the display's minimum luminance.
    pub min_luminance: Option<f32>,
    /// Config override of the display's maximum frame-average luminance.
    pub max_fall: Option<f32>,
    /// The monitor's ICC profile (`icc_profile`): the encoding of its SDR framebuffer. Never
    /// part of the HDR state.
    pub profile: Option<crate::color::icc::DisplayProfile>,
    /// The file `profile` was read from and what that file was then (its length and time of
    /// change), so a file that is as it was is not read again; kept for one that did not read
    /// too, which is then not tried again until it changes.
    profile_source: Option<(String, Option<(u64, std::time::SystemTime)>)>,
    /// `hdr = "auto"`: how long to stay in HDR after the last HDR surface disappeared.
    pub auto_hdr_timeout: Duration,
    /// A requested state waiting for the page flip in flight.
    pub pending: Option<PendingColorState>,
    /// The `hdr = "auto"` fall-back-to-SDR timer.
    pub auto_timer: Option<RegistrationToken>,
    /// Whether the last render of this output showed an HDR surface.
    pub hdr_content: bool,
    /// The image description of the fullscreen window in the last render, if any.
    pub fullscreen_content: Option<ImageDescription>,
    /// The HDR description (with mastering / light-level metadata) adopted from fullscreen HDR
    /// content; the source of `HDR_OUTPUT_METADATA` while that content shows and for the
    /// grace after it ([`OutputColor::expire_content_metadata`]), cleared then and when the
    /// output goes back to SDR.
    pub content_metadata: Option<ImageDescription>,
    /// Since when the content [`OutputColor::content_metadata`] came from is no longer what
    /// the output shows; `None` while it shows and while nothing is adopted.
    pub content_gone_since: Option<Instant>,
    /// When the last content-driven metadata change was requested (coalescing).
    pub last_content_change: Option<Instant>,
    /// The timer applying a coalesced content-driven metadata change.
    pub metadata_timer: Option<RegistrationToken>,
    /// The `HDR_OUTPUT_METADATA` blob currently referenced by the connector.
    pub blob: Option<u64>,
    /// The connector properties, when the connector has them.
    pub props: Option<ConnectorColorProps>,
    /// The swapchain format chosen at initialisation, used again for SDR.
    pub sdr_format: Fourcc,
    /// The connector state must be checked (and re-committed) after the next presented frame.
    pub reapply: bool,
    /// A target that failed to apply; not retried by the content-driven paths (see
    /// [`OutputColor::is_failed`]). Cleared by a config reload, `toggle-hdr`, a successful
    /// state change and a session activation.
    pub failed: Option<OutputColorState>,
    /// FP16 is accepted by the primary plane (logged).
    pub fp16_plane: bool,
    /// FP16 is a render target format of the renderer (logged).
    pub fp16_render: bool,
    /// The screenshot tool shows a frozen picture of this output: no content-driven colour change
    /// (the `hdr = "auto"` switch and its timer, adopted fullscreen metadata) until it is released.
    /// What the frozen picture covers must not switch the output under it, or the picture the user
    /// is selecting from would change brightness while they look at it.
    pub hold: bool,
}

impl OutputColor {
    /// Creates the state for a freshly connected output (SDR until something requests HDR).
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: &OutputConfig,
        capabilities: HdrCapabilities,
        display_primaries: Option<Primaries>,
        props: Option<ConnectorColorProps>,
        fp16_plane: bool,
        fp16_render: bool,
        sdr_format: Fourcc,
        disable_hdr: bool,
    ) -> Self {
        let hdr_capable =
            !disable_hdr && capabilities.supports_pq_bt2020() && props.is_some() && fp16_plane && fp16_render;
        let mut color = OutputColor {
            mode: ColorMode::Sdr,
            override_mode: None,
            state: OutputColorState::SDR,
            hdr_capable,
            capabilities,
            display_primaries,
            sdr_white: OutputColorState::DEFAULT_SDR_WHITE,
            brightness: 1.0,
            night: None,
            sdr_transfer: SdrTransfer::Gamma22,
            sdr_saturation: 1.0,
            max_luminance: None,
            min_luminance: None,
            max_fall: None,
            profile: None,
            profile_source: None,
            auto_hdr_timeout: Duration::from_secs(3),
            pending: None,
            auto_timer: None,
            hdr_content: false,
            fullscreen_content: None,
            content_metadata: None,
            content_gone_since: None,
            last_content_change: None,
            metadata_timer: None,
            blob: None,
            props,
            sdr_format,
            reapply: false,
            failed: None,
            fp16_plane,
            fp16_render,
            hold: false,
        };
        color.apply_config(config);
        color.state = color.sdr_state();
        color
    }

    /// Creates the state for a headless output (04 §4.2 "HDR"): what `capabilities` claims
    /// (`,hdr`) is taken as the display's, and HDR only needs the renderer to render FP16
    /// offscreen (`fp16_render`), since the switch is a new target rather than connector
    /// properties and a primary plane's format.
    pub fn headless(
        config: &OutputConfig,
        capabilities: HdrCapabilities,
        fp16_render: bool,
        sdr_format: Fourcc,
        disable_hdr: bool,
    ) -> Self {
        let hdr_capable = !disable_hdr && capabilities.supports_pq_bt2020() && fp16_render;
        let mut color = OutputColor::new(
            config,
            capabilities,
            None,
            None,
            false,
            fp16_render,
            sdr_format,
            disable_hdr,
        );
        color.hdr_capable = hdr_capable;
        color
    }

    /// The output's final display resolve for a frame that shows real HDR content or none
    /// (`hdr_content`): its brightness, and the night light's tint unless that content is to be
    /// left exact ([`Night::over_hdr`]).
    pub fn presentation(&self, hdr_content: bool) -> Presentation {
        let tint = match self.night {
            Some(night) if night.over_hdr || !hdr_content => {
                crate::color::math::white_gains(night.kelvin, &self.state.description.primaries)
            }
            _ => crate::color::math::NO_TINT,
        };
        Presentation {
            brightness: self.brightness,
            tint,
        }
    }

    /// Takes the colour settings of `config` (mode, SDR mapping, metadata overrides, timeout)
    /// and drops any `toggle-hdr` override and failure memory.
    pub fn apply_config(&mut self, config: &OutputConfig) {
        self.brightness = config.brightness;
        self.mode = config.hdr;
        self.override_mode = None;
        self.failed = None;
        self.sdr_white = if config.sdr_white.is_finite() && config.sdr_white > 0.0 {
            config.sdr_white
        } else {
            warn!(sdr_white = config.sdr_white, "invalid sdr_white, using the default");
            OutputColorState::DEFAULT_SDR_WHITE
        };
        self.sdr_transfer = config.sdr_transfer;
        let saturation = 0.0..=OutputColorState::MAX_SDR_SATURATION;
        self.sdr_saturation = if config.sdr_saturation.is_finite() && saturation.contains(&config.sdr_saturation) {
            config.sdr_saturation
        } else {
            warn!(sdr_saturation = config.sdr_saturation, "invalid sdr_saturation, using 1.0");
            1.0
        };
        let positive = |value: Option<f32>| value.filter(|v| v.is_finite() && *v > 0.0);
        self.max_luminance = positive(config.max_luminance);
        self.min_luminance = positive(config.min_luminance).or(config.min_luminance.filter(|v| *v == 0.0));
        self.max_fall = positive(config.max_fall);
        self.apply_profile(config.icc_profile.as_deref());
        self.auto_hdr_timeout = if config.auto_hdr_timeout.is_finite() && config.auto_hdr_timeout >= 0.0 {
            Duration::from_secs_f32(config.auto_hdr_timeout.min(3600.0))
        } else {
            Duration::from_secs(3)
        };
    }

    /// The mode in effect: the toggle override, else the configured one.
    pub fn effective_mode(&self) -> ColorMode {
        self.override_mode.unwrap_or(self.mode)
    }

    /// The state that will be current once any pending request has been applied.
    pub fn current_target(&self) -> OutputColorState {
        self.pending.map(|pending| pending.target).unwrap_or(self.state)
    }

    /// Takes the ICC profile `setting` names (`icc_profile`), or none. A file that is as it
    /// was when it was last read is not read again. One that cannot be used is said once and
    /// leaves the output without a profile: sRGB, as every monitor without one.
    fn apply_profile(&mut self, setting: Option<&str>) {
        let Some(setting) = setting.filter(|setting| !setting.is_empty()) else {
            self.profile = None;
            self.profile_source = None;
            return;
        };
        let path = crate::color::icc::path_of(setting);
        let stamp = path
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|meta| (meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH)));
        let source = (setting.to_owned(), stamp);
        if self.profile_source.as_ref() == Some(&source) {
            return;
        }
        self.profile_source = Some(source);
        self.profile = match path.as_deref().map(crate::color::icc::load) {
            Some(Ok(profile)) => {
                info!(
                    profile = setting,
                    name = profile.name.as_deref().unwrap_or(""),
                    primaries = ?profile.primaries,
                    curve = ?profile.transfer,
                    curve_error = profile.curve_error,
                    "ICC profile read"
                );
                if profile.curve_error > 0.02 {
                    warn!(
                        profile = setting,
                        curve = ?profile.transfer,
                        "the profile's tone curve is no power curve: the closest one is used, up to {:.1} % off",
                        profile.curve_error * 100.0
                    );
                }
                Some(profile)
            }
            Some(Err(err)) => {
                warn!(profile = setting, "icc_profile is not used: {err}");
                None
            }
            None => {
                warn!(profile = setting, "icc_profile is not used: not an absolute path (or one under ~/)");
                None
            }
        };
    }

    /// The encoding of the SDR framebuffer: the monitor's own primaries and curve where an ICC
    /// profile says what they are, sRGB otherwise.
    fn sdr_description(&self) -> ImageDescription {
        match &self.profile {
            Some(profile) => ImageDescription {
                transfer: profile.transfer,
                primaries: profile.primaries,
                ..ImageDescription::SDR_SRGB
            },
            None => ImageDescription::SDR_SRGB,
        }
    }

    /// The SDR state with the configured SDR mapping parameters.
    pub fn sdr_state(&self) -> OutputColorState {
        OutputColorState {
            description: self.sdr_description(),
            sdr_white: self.sdr_white,
            sdr_transfer: self.sdr_transfer,
            // Kept with the rest of the SDR mapping, and like it read in HDR mode only.
            sdr_saturation: self.sdr_saturation,
            hdr_display: false,
            hdr_to_sdr: HdrToSdr::Clip,
        }
    }

    /// The mastering display and light levels of the display itself: EDID values with the
    /// configuration overrides applied.
    fn display_metadata(&self) -> (MasteringDisplay, f32, Option<f32>) {
        let max_luminance = self
            .max_luminance
            .or(self.capabilities.max_luminance)
            .unwrap_or(DEFAULT_MAX_LUMINANCE);
        let min_luminance = self
            .min_luminance
            .or(self.capabilities.min_luminance)
            .unwrap_or(DEFAULT_MIN_LUMINANCE)
            .min(max_luminance);
        let mastering = MasteringDisplay {
            primaries: self.display_primaries.unwrap_or(Primaries::BT2020),
            min_luminance,
            max_luminance,
        };
        (mastering, max_luminance, self.max_fall.or(self.capabilities.max_fall))
    }

    /// Records what the render at `now` showed as the fullscreen window's description and
    /// adopts its HDR metadata (see [`OutputColor::content_metadata`]). When what it shows
    /// carries none (another window, the desktop, HDR content without metadata), what was
    /// adopted describes the picture no longer: the time is noted, and
    /// [`OutputColor::expire_content_metadata`] drops it after the grace.
    pub fn set_fullscreen_content(&mut self, content: Option<ImageDescription>, now: Instant) {
        self.fullscreen_content = content;
        match content.filter(has_content_metadata) {
            Some(content) => {
                self.content_metadata = Some(content);
                self.content_gone_since = None;
            }
            None if self.content_metadata.is_some() => {
                self.content_gone_since.get_or_insert(now);
            }
            None => {}
        }
    }

    /// Drops the adopted content metadata once the content it came from has not been shown for
    /// [`OutputColor::auto_hdr_timeout`], so that [`OutputColor::hdr_state`] is the display's
    /// own again. Returns how long that is still away (`None`: nothing is waiting), for the
    /// caller's timer: nothing renders on an idle desktop, so nothing else would come back.
    ///
    /// Nothing happens while the output is held ([`OutputColor::hold`]), and nothing in `auto`
    /// mode while no HDR content is visible: the output is on its way back to SDR then, which
    /// forgets the metadata anyway, and one modeset is enough.
    pub fn expire_content_metadata(&mut self, now: Instant) -> Option<Duration> {
        let since = self.content_gone_since?;
        if self.hold || (self.effective_mode() == ColorMode::Auto && !self.hdr_content) {
            return None;
        }
        let left = self.auto_hdr_timeout.saturating_sub(now.saturating_duration_since(since));
        // A timer may fire a little early: what is left of a millisecond is not waited for.
        if left > Duration::from_millis(1) {
            return Some(left);
        }
        self.content_metadata = None;
        self.content_gone_since = None;
        None
    }

    /// Bookkeeping once `target` is the output's state: a return to SDR forgets the adopted
    /// content metadata and the coalescing history, so the next HDR session starts afresh.
    pub fn state_applied(&mut self, target: OutputColorState) {
        self.state = target;
        self.failed = None;
        if !target.is_hdr() {
            self.content_metadata = None;
            self.content_gone_since = None;
            self.last_content_change = None;
        }
    }

    /// How long a content-driven metadata change requested at `now` has to wait so that
    /// consecutive changes are at least [`METADATA_COALESCE`] apart (`None`: apply now).
    pub fn content_change_delay(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.saturating_duration_since(self.last_content_change?);
        METADATA_COALESCE.checked_sub(elapsed).filter(|remaining| !remaining.is_zero())
    }

    /// The HDR state: PQ / BT.2020 with the metadata adopted from fullscreen HDR content when
    /// there is any (mastering display and/or content light levels; missing parts are taken
    /// from the display), else the display's own values.
    pub fn hdr_state(&self) -> OutputColorState {
        let (display_mastering, display_max, display_fall) = self.display_metadata();
        let content_metadata = self.content_metadata.filter(has_content_metadata);
        let (mastering, max_cll, max_fall) = match content_metadata {
            Some(content) => {
                let mastering = content.mastering.unwrap_or(display_mastering);
                (mastering, content.max_cll, content.max_fall)
            }
            None => (display_mastering, Some(display_max), display_fall),
        };
        OutputColorState::hdr(Some(mastering), max_cll, max_fall, self.sdr_white, self.sdr_transfer)
            .with_sdr_saturation(self.sdr_saturation)
    }

    /// The state the output should be in according to the effective mode, the capabilities
    /// and (for `auto`) the content shown.
    pub fn desired_state(&self) -> OutputColorState {
        if !self.hdr_capable {
            return self.sdr_state();
        }
        match self.effective_mode() {
            ColorMode::Sdr => self.sdr_state(),
            ColorMode::Hdr => self.hdr_state(),
            ColorMode::Auto => {
                if self.hdr_content || self.current_target().is_hdr() {
                    self.hdr_state()
                } else {
                    self.sdr_state()
                }
            }
        }
    }

    /// The peak the display can show, cd/m², for tone-mapping screenshots: the configured or EDID
    /// maximum luminance while the output is in HDR mode, else [`DEFAULT_MAX_LUMINANCE`]. In SDR
    /// mode the user saw HDR content clipped at reference white whatever the panel can do, so the
    /// display is no bound on it and a common mastering peak stands in.
    pub fn display_peak(&self) -> f32 {
        if self.state.is_hdr() {
            self.display_metadata().1
        } else {
            DEFAULT_MAX_LUMINANCE
        }
    }

    /// Whether HDR is in use or requested.
    pub fn wants_hdr(&self) -> bool {
        self.current_target().is_hdr()
    }

    /// Whether `target` must not be retried by the content-driven paths because it (or, for an
    /// HDR target, any HDR state) failed to apply: a driver that rejects HDR does not accept it
    /// with different metadata either, and the adopted content metadata changes the exact
    /// state whenever a fullscreen window comes and goes.
    pub fn is_failed(&self, target: &OutputColorState) -> bool {
        self.failed
            .as_ref()
            .is_some_and(|failed| failed == target || (failed.is_hdr() && target.is_hdr()))
    }

    /// A one-line summary of the capabilities for the log.
    pub fn describe_capabilities(&self) -> String {
        let caps = &self.capabilities;
        format!(
            "pq={} hlg={} bt2020_rgb={} max_luminance={} max_fall={} min_luminance={} connector_props={} fp16_plane={} fp16_render={} hdr_capable={}",
            caps.pq,
            caps.hlg,
            caps.bt2020_rgb,
            describe_luminance(caps.max_luminance),
            describe_luminance(caps.max_fall),
            describe_luminance(caps.min_luminance),
            self.props.is_some(),
            self.fp16_plane,
            self.fp16_render,
            self.hdr_capable
        )
    }
}

/// What a render of an output makes the content-driven paths do (see [`content_decision`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContentDecision {
    /// Cancel the `hdr = "auto"` fall-back timer (HDR content is back, or the mode is no longer
    /// `auto`).
    pub cancel_timer: bool,
    /// Arm the `hdr = "auto"` fall-back timer (no HDR content is visible on an HDR output).
    pub arm_timer: bool,
    /// The colour state to request, if any.
    pub change: Option<ContentChange>,
}

/// A colour state change decided by [`content_decision`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ContentChange {
    /// Switch between SDR and HDR, requested at once.
    Switch(OutputColorState, ColorChangeReason),
    /// New HDR metadata on an HDR output: a modeset, so rate-limited by [`METADATA_COALESCE`].
    Metadata(OutputColorState),
    /// Same mode, same blob: only the SDR mapping differs (the configuration).
    Mapping(OutputColorState),
}

/// The content-driven decisions after a render of the output `color` belongs to: `hdr = "auto"`
/// switching (with its fall-back timer) and metadata updates for fullscreen HDR content. Nothing at
/// all while [`OutputColor::hold`] is set, so a frozen screen neither switches nor arms or cancels
/// the timer; the content keeps being recorded, so the first decision after the release sees what
/// is shown then.
pub fn content_decision(color: &OutputColor) -> ContentDecision {
    if color.hold || !color.hdr_capable {
        return ContentDecision::default();
    }
    let mode = color.effective_mode();
    let current = color.current_target();
    let target = color.desired_state();
    let hdr_content = color.hdr_content;

    let mut decision = ContentDecision {
        arm_timer: mode == ColorMode::Auto && !hdr_content && current.is_hdr() && color.auto_timer.is_none(),
        cancel_timer: color.auto_timer.is_some() && (mode != ColorMode::Auto || hdr_content),
        change: None,
    };
    if target == current || color.is_failed(&target) {
        return decision;
    }
    decision.change = Some(if target.is_hdr() != current.is_hdr() {
        let reason = if mode == ColorMode::Auto {
            ColorChangeReason::Auto
        } else {
            ColorChangeReason::Config
        };
        ContentChange::Switch(target, reason)
    } else if target.is_hdr() && metadata_differs(&target, &current) {
        ContentChange::Metadata(target)
    } else {
        ContentChange::Mapping(target)
    });
    decision
}

fn describe_luminance(value: Option<f32>) -> String {
    value.map(|v| format!("{v}")).unwrap_or_else(|| "unknown".into())
}

/// Whether the output on `crtc` has no metadata timer running.
fn surface_has_no_metadata_timer(state: &Skarn, node: DrmNode, crtc: crtc::Handle) -> bool {
    state
        .backend
        .devices
        .get(&node)
        .and_then(|device| device.surfaces.get(&crtc))
        .is_some_and(|surface| surface.color.metadata_timer.is_none())
}

/// Whether `description` is HDR content carrying static metadata worth sending to the display.
fn has_content_metadata(description: &ImageDescription) -> bool {
    description.is_hdr() && (description.mastering.is_some() || description.max_cll.is_some() || description.max_fall.is_some())
}

/// Whether two states encode different `HDR_OUTPUT_METADATA` blobs (an SDR state has none).
pub fn metadata_differs(a: &OutputColorState, b: &OutputColorState) -> bool {
    let blob = |state: &OutputColorState| state.is_hdr().then(|| HdrOutputMetadata::from_state(state));
    blob(a) != blob(b)
}

/// A one-line description of a colour state for the log.
pub fn describe_state(state: &OutputColorState) -> String {
    if state.is_hdr() {
        let description = &state.description;
        let mastering = description
            .mastering
            .map(|m| format!("{}-{} cd/m²", m.min_luminance, m.max_luminance))
            .unwrap_or_else(|| "none".into());
        format!(
            "HDR (PQ/BT.2020, mastering {}, max_cll {}, max_fall {}, sdr_white {} cd/m², sdr_transfer {:?}, sdr_saturation {})",
            mastering,
            describe_luminance(description.max_cll),
            describe_luminance(description.max_fall),
            state.sdr_white,
            state.sdr_transfer,
            state.sdr_saturation
        )
    } else {
        format!(
            "SDR (sRGB; sdr_white {} cd/m², sdr_transfer {:?}, sdr_saturation {} for HDR mode)",
            state.sdr_white, state.sdr_transfer, state.sdr_saturation
        )
    }
}

/// Swapchain formats tried for HDR, best first.
const HDR_FORMATS: &[Fourcc] = &[Fourcc::Abgr16161616f, Fourcc::Xbgr16161616f, Fourcc::Abgr2101010];

/// The swapchain formats to try for HDR, best first. NVIDIA VRR outputs default to 10-bit PQ:
/// the RTX 5090 lost its device when VRR went off with FP16, while the same HDR session with
/// AB30 survived the switches. This is a workaround, not a diagnosed driver fault. The explicit
/// override permits either preference. See the VRR investigation in docs/ARCHITECTURE.md.
fn hdr_formats(prefer_10bit: Option<bool>, nvidia_vrr: bool) -> Vec<Fourcc> {
    let mut formats = HDR_FORMATS.to_vec();
    if prefer_10bit.unwrap_or(nvidia_vrr) {
        formats.sort_by_key(|code| *code != Fourcc::Abgr2101010);
    }
    formats
}

/// Whether `code` is one of the FP16 formats.
pub fn is_fp16(code: Fourcc) -> bool {
    matches!(code, Fourcc::Abgr16161616f | Fourcc::Xbgr16161616f)
}

/// The explicit (non-`Invalid`) modifiers `formats` lists for `code`.
fn explicit_modifiers(formats: &FormatSet, code: Fourcc) -> Vec<Modifier> {
    formats
        .iter()
        .filter(|format| format.code == code && format.modifier != Modifier::Invalid)
        .map(|format| format.modifier)
        .collect()
}

/// Whether a connector property commit failed only because this process is not the DRM
/// master right now (`EACCES`: the session is being paused, another master owns the device).
/// Such a failure says nothing about the target and is retried, not remembered as failed.
fn commit_error_is_transient(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied
}

/// Whether a swapchain format change failed for a transient reason (the device is inactive or
/// another master holds it) rather than because the format is unusable.
fn format_error_is_transient(err: &SkarnFrameError) -> bool {
    classify_frame_error(err).is_transient()
}

impl Skarn {
    /// Requests `target` for the output on `crtc`. Applied immediately when no page flip is in
    /// flight, otherwise right after the flip completes; on an output that is off, when it is
    /// switched back on (no connector-property commit on a disabled CRTC). HDR requests on
    /// outputs that cannot do HDR are refused with a warning.
    pub fn request_color_state(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        target: OutputColorState,
        reason: ColorChangeReason,
    ) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        if target.is_hdr() && !surface.color.hdr_capable {
            warn!(output = surface.output.name(), %reason, "HDR requested but the output does not support it");
            return;
        }
        if surface.color.state == target {
            surface.color.pending = None;
            return;
        }
        if surface.power.hold_color() {
            debug!(output = surface.output.name(), %reason, "the output is off: holding the colour state change until it is on");
            surface.color.pending = Some(PendingColorState { target, reason });
            return;
        }
        if surface.frame_pending() {
            debug!(output = surface.output.name(), %reason, "deferring the colour state change until the page flip completes");
            surface.color.pending = Some(PendingColorState { target, reason });
            return;
        }
        self.apply_color_state(node, crtc, target, reason);
    }

    /// Applies `target` now: swapchain format, connector properties, buffer reset, protocol
    /// notification. Returns whether the output is in `target` afterwards.
    ///
    /// While the DRM device is inactive (the session is paused: a late vblank applying a parked
    /// request, a config reload or the auto-HDR timer while another VT is active) nothing is
    /// committed and the request is parked in [`OutputColor::pending`] for the session
    /// activation ([`Skarn::reapply_output_color`]). The same goes for a commit that fails
    /// because the master was lost in the meantime: such failures are never remembered in
    /// [`OutputColor::failed`], only real rejections of the target are.
    pub(crate) fn apply_color_state(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        target: OutputColorState,
        reason: ColorChangeReason,
    ) -> bool {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return false;
        };
        let Some(kms) = device.kms.as_ref() else {
            return self.apply_headless_color_state(node, crtc, target, reason);
        };
        let allocator = kms.drm_output_manager.allocator().clone();
        let render_formats = device.renderer.render_formats();
        let device_fd = kms.drm_output_manager.device().device_fd().clone();
        let device_active = kms.drm_output_manager.device().is_active();
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return false;
        };
        let Some(drm_output) = surface.sink.drm() else {
            return false;
        };
        let output = surface.output.clone();
        let output_name = output.name();
        let connector = surface.connector;
        if !device_active {
            // `OutputColor::reapply` is left alone as well: the check runs after activation.
            if target != surface.color.state {
                debug!(output = output_name, %reason, "device inactive, parking the colour state change until the session is activated");
                surface.color.pending = Some(PendingColorState { target, reason });
            }
            return false;
        }
        surface.color.pending = None;

        let current = surface.color.state;
        let was_hdr = current.is_hdr();
        let want_hdr = target.is_hdr();
        if want_hdr && !surface.color.hdr_capable {
            warn!(output = output_name, %reason, "HDR requested but the output does not support it");
            return false;
        }

        let format_change = was_hdr != want_hdr;
        let target_blob = want_hdr.then(|| HdrOutputMetadata::from_state(&target).to_blob());
        let current_blob = was_hdr.then(|| HdrOutputMetadata::from_state(&current).to_blob());
        // A pending re-apply is consumed here whatever happens: a failing commit is not retried
        // after every frame (the next session activation or state change tries again).
        let reapply = std::mem::take(&mut surface.color.reapply);
        let connector_props = surface.color.props.filter(|props| {
            format_change
                || target_blob != current_blob
                || (reapply && !props.matches(&device_fd, connector, current_blob.as_ref()))
        });
        let connector_change = connector_props.is_some();

        // 1. The swapchain format.
        let previous_format = drm_output
            .with_compositor(|compositor| (compositor.format(), compositor.modifiers().to_vec()));
        let mut new_format: Option<(Fourcc, Vec<Modifier>)> = None;
        if format_change {
            let candidates: Vec<Fourcc> = if want_hdr {
                // Use capability rather than the current VRR mode: a later config change can
                // enable VRR without changing the HDR swapchain.
                let nvidia_vrr = super::device::is_nvidia(kms.drm_output_manager.device()) && surface.vrr.supported();
                if nvidia_vrr && self.backend.options.hdr_10bit.is_none() {
                    info!(output = output_name, "preferring 10-bit HDR for the NVIDIA VRR workaround");
                }
                hdr_formats(self.backend.options.hdr_10bit, nvidia_vrr)
            } else {
                vec![surface.color.sdr_format]
            };
            let mut transient_failure = false;
            for (index, code) in candidates.iter().copied().enumerate() {
                let modifiers = explicit_modifiers(&render_formats, code);
                if modifiers.is_empty() {
                    debug!(output = output_name, ?code, "renderer has no explicit modifiers for this format");
                    continue;
                }
                let result = drm_output
                    .with_compositor(|compositor| compositor.set_format(allocator.clone(), code, modifiers.iter().copied()));
                match result {
                    Ok(()) => {
                        if want_hdr && index > 0 {
                            warn!(
                                output = output_name,
                                ?code,
                                "preferred HDR swapchain format unavailable, falling back"
                            );
                        }
                        new_format = Some((code, modifiers));
                        break;
                    }
                    Err(err) => {
                        if format_error_is_transient(&err) {
                            // The device was lost underneath us: no other format is going
                            // to fare better, and none of them is at fault.
                            transient_failure = true;
                            debug!(output = output_name, ?code, "swapchain format change rejected transiently: {err}");
                            break;
                        }
                        debug!(output = output_name, ?code, "swapchain format rejected: {err}");
                    }
                }
            }
            if new_format.is_none() {
                if transient_failure {
                    warn!(
                        output = output_name,
                        %reason,
                        "the device is not available for the swapchain format change to {}; retrying after the next frame or session activation",
                        describe_state(&target)
                    );
                    surface.color.pending = Some(PendingColorState { target, reason });
                    return false;
                }
                error!(
                    output = output_name,
                    %reason,
                    "cannot switch the swapchain format for {}; staying in {}",
                    describe_state(&target),
                    describe_state(&current)
                );
                surface.color.failed = Some(target);
                return false;
            }
        }

        // 2. The connector properties.
        if let Some(props) = connector_props {
            match props.commit(&device_fd, connector, target_blob.as_ref()) {
                Ok(new_blob) => {
                    if let Some(old) = surface.color.blob.take() {
                        if let Err(err) = device_fd.destroy_property_blob(old) {
                            debug!(output = output_name, "failed to destroy the previous HDR metadata blob: {err}");
                        }
                    }
                    surface.color.blob = new_blob;
                }
                Err(err) => {
                    let transient = commit_error_is_transient(&err);
                    if transient {
                        warn!(
                            output = output_name,
                            %reason,
                            "committing the connector colour properties failed: {err}; retrying after the next frame or session activation"
                        );
                    } else {
                        error!(
                            output = output_name,
                            %reason,
                            "committing the connector colour properties failed: {err}; staying in {}",
                            describe_state(&current)
                        );
                    }
                    if new_format.is_some() {
                        let (code, modifiers) = previous_format;
                        let reverted = drm_output.with_compositor(|compositor| {
                            compositor.set_format(allocator.clone(), code, modifiers.iter().copied())
                        });
                        if let Err(err) = reverted {
                            error!(output = output_name, "failed to revert the swapchain format: {err}");
                        }
                        drm_output.reset_buffers();
                    }
                    if transient {
                        surface.color.pending = Some(PendingColorState { target, reason });
                    } else {
                        surface.color.failed = Some(target);
                    }
                    return false;
                }
            }
        }

        // 3. Full frame next. A change of the SDR mapping alone (sdr_white, sdr_transfer)
        // touches neither the format nor the connector, but the content on screen was drawn
        // with the old conversion and nothing damages it: reset the buffers for any change.
        if format_change || connector_change {
            // Kept on purpose although smithay leaks one MODE_ID blob per `reset_state` whose
            // mode is unchanged: the reset guarantees a full modeset for the first frame after
            // a swapchain pixel-format change, which NVIDIA needs to pick the new format up.
            let reset = drm_output.with_compositor(|compositor| compositor.reset_state());
            if let Err(err) = reset {
                warn!(output = output_name, "failed to reset the compositor state: {err}");
            }
        }
        if format_change || connector_change || target != current {
            drm_output.reset_buffers();
        }
        surface.color.state_applied(target);
        if !(format_change || connector_change || target != current) {
            // A re-apply check that found the connector as expected.
            return true;
        }
        let (format, modifiers) = new_format.unwrap_or(previous_format);
        info!(
            output = output_name,
            %reason,
            ?format,
            ?modifiers,
            "colour state: {} -> {}{}",
            describe_state(&current),
            describe_state(&target),
            target_blob
                .as_ref()
                .and_then(|blob| HdrOutputMetadata::from_blob(blob))
                .map(|metadata| format!("; HDR_OUTPUT_METADATA {metadata}"))
                .unwrap_or_default()
        );
        // 4. Everyone else.
        crate::color::protocol::ColorManagementState::output_changed(self, &output, &target);
        self.gamma_output_color_changed(&output, target.is_hdr());
        self.schedule_repaint_output(&output);
        true
    }

    /// [`Skarn::apply_color_state`] for a headless output (04 §4.2 "HDR"): the target's format
    /// follows the state (FP16 for HDR, the SDR format again for SDR), then the frame is redrawn
    /// completely and the clients are told, as on KMS. There are no connector properties, and
    /// the device is never inactive. A target that cannot be created is remembered as failed,
    /// like a swapchain format KMS rejects.
    fn apply_headless_color_state(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        target: OutputColorState,
        reason: ColorChangeReason,
    ) -> bool {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return false;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return false;
        };
        let output = surface.output.clone();
        let output_name = output.name();
        let Some(sink) = surface.sink.headless_mut() else {
            return false;
        };
        surface.color.pending = None;
        // Consumed as on KMS; nothing is committed that could need checking.
        surface.color.reapply = false;
        let current = surface.color.state;
        let want_hdr = target.is_hdr();
        if want_hdr && !surface.color.hdr_capable {
            warn!(output = output_name, %reason, "HDR requested but the output does not support it");
            return false;
        }
        if target == current {
            surface.color.state_applied(target);
            return true;
        }
        if current.is_hdr() != want_hdr {
            let sdr_format = [surface.color.sdr_format];
            let formats = if want_hdr {
                HEADLESS_HDR_FORMATS
            } else {
                &sdr_format[..]
            };
            if let Err(err) = sink.set_format(&mut device.renderer, &output, formats) {
                error!(
                    output = output_name,
                    %reason,
                    "cannot switch the headless target for {}: {err}; staying in {}",
                    describe_state(&target),
                    describe_state(&current)
                );
                surface.color.failed = Some(target);
                return false;
            }
        }
        // The SDR mapping alone may have changed: what is on the target was drawn with the old
        // conversion, and nothing damages it.
        surface.sink.reset_buffers();
        let format = surface.sink.format();
        surface.color.state_applied(target);
        info!(
            output = output_name,
            %reason,
            ?format,
            "colour state: {} -> {}",
            describe_state(&current),
            describe_state(&target)
        );
        crate::color::protocol::ColorManagementState::output_changed(self, &output, &target);
        self.gamma_output_color_changed(&output, target.is_hdr());
        self.schedule_repaint_output(&output);
        true
    }

    /// Brings the colour state of every output of `node` back in order after the session was
    /// re-activated: the failure memory is dropped (a resume retries once), a request parked
    /// while the device was inactive (or, without one, whatever the mode wants now) is applied,
    /// and the connector properties of the outputs that keep their state are restored if
    /// another DRM master changed them.
    ///
    /// Must run after [`Skarn::schedule_repaint_device`] forgot the in-flight frame, so the
    /// requests are applied at once and the first frame after the resume is drawn in the right
    /// state.
    pub fn reapply_output_color(&mut self, node: DrmNode) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(kms) = device.kms.as_ref() else {
            return;
        };
        let device_fd = kms.drm_output_manager.device().device_fd().clone();
        let mut requests: Vec<(crtc::Handle, String, OutputColorState, ColorChangeReason)> = Vec::new();
        for (crtc, surface) in device.surfaces.iter_mut() {
            // The kernel's VRR state may have been reset while the session was away.
            surface.vrr.reset();
            surface.color.failed = None;
            // An output that is off stays dark: what it should show is applied when it is
            // switched on, and its connector checked after its first frame (`power_on`).
            if surface.power.is_off() {
                if surface.color.pending.is_none() && surface.color.desired_state() != surface.color.state {
                    surface.color.pending = Some(PendingColorState {
                        target: surface.color.desired_state(),
                        reason: ColorChangeReason::Session,
                    });
                }
                surface.power.held_color |= surface.color.pending.is_some();
                continue;
            }
            let (target, reason) = match surface.color.pending.take() {
                Some(pending) => (pending.target, pending.reason),
                None => (surface.color.desired_state(), ColorChangeReason::Session),
            };
            if target != surface.color.state {
                // The change commits the connector anyway; make it check the properties even
                // when neither the format nor the metadata differ (SDR mapping only).
                surface.color.reapply = surface.color.props.is_some();
                requests.push((*crtc, surface.output.name(), target, reason));
                continue;
            }
            let Some(props) = surface.color.props else {
                continue;
            };
            let blob = surface
                .color
                .state
                .is_hdr()
                .then(|| HdrOutputMetadata::from_state(&surface.color.state).to_blob());
            if props.matches(&device_fd, surface.connector, blob.as_ref()) {
                surface.color.reapply = false;
                continue;
            }
            match props.commit(&device_fd, surface.connector, blob.as_ref()) {
                Ok(new_blob) => {
                    if let Some(old) = surface.color.blob.take() {
                        let _ = device_fd.destroy_property_blob(old);
                    }
                    surface.color.blob = new_blob;
                    surface.color.reapply = false;
                    surface.sink.reset_buffers();
                    info!(
                        output = surface.output.name(),
                        "re-applied the connector colour properties for {}",
                        describe_state(&surface.color.state)
                    );
                }
                Err(err) => {
                    warn!(
                        output = surface.output.name(),
                        "re-applying the connector colour properties failed: {err}; retrying after the next frame"
                    );
                    surface.color.reapply = true;
                }
            }
        }
        for (crtc, output_name, target, reason) in requests {
            info!(
                output = output_name,
                %reason,
                "retrying the colour state change to {} after the session activation",
                describe_state(&target)
            );
            self.request_color_state(node, crtc, target, reason);
        }
    }

    /// Marks every output of `node` for a connector property check after its next presented
    /// frame (used after the device state was reset).
    ///
    /// The failure memory is kept: a reset caused by a driver rejecting HDR (see
    /// [`Skarn::fall_back_to_sdr`]) must not make the content-driven paths retry HDR right away.
    pub(crate) fn mark_color_reapply(&mut self, node: DrmNode) {
        if let Some(device) = self.backend.devices.get_mut(&node) {
            for surface in device.surfaces.values_mut() {
                if surface.color.props.is_some() {
                    surface.color.reapply = true;
                }
            }
        }
    }

    /// The driver rejected `error` frames in a row while the output on `crtc` is in HDR (the
    /// `TEST_ONLY` commit of the switch passed, the real commits do not): go back to SDR and
    /// remember the HDR state as failed so `hdr = "auto" | "on"` and the content metadata do
    /// not flip straight back. A config reload, `toggle-hdr` or the next session activation
    /// retries HDR explicitly. Nothing happens for an output that is not in HDR.
    pub(crate) fn fall_back_to_sdr(&mut self, node: DrmNode, crtc: crtc::Handle, error: &str) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        let hdr_target = surface.color.state;
        if !hdr_target.is_hdr() {
            return;
        }
        let sdr = surface.color.sdr_state();
        error!(
            output = surface.output.name(),
            "the driver rejects the HDR configuration ({error}); falling back to {} until a config reload, toggle-hdr or session activation retries HDR",
            describe_state(&sdr)
        );
        if let Some(token) = surface.color.auto_timer.take() {
            self.handle.remove(token);
        }
        self.request_color_state(node, crtc, sdr, ColorChangeReason::Fallback);
        if let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        {
            // After `state_applied` cleared it: the HDR state is what must not be retried.
            surface.color.failed = Some(hdr_target);
        }
    }

    /// Content-driven decisions after a render of `crtc` ([`content_decision`]): `hdr = "auto"`
    /// switching (with the fall-back timer) and metadata updates for fullscreen HDR content.
    pub(crate) fn update_auto_hdr(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        // Metadata adopted from content that is gone: dropped once its grace is over, which the
        // decision below then sees as a change of metadata; until then a timer brings us back.
        let grace = surface.color.expire_content_metadata(Instant::now());
        let decision = content_decision(&surface.color);
        if decision.cancel_timer {
            if let Some(token) = surface.color.auto_timer.take() {
                self.handle.remove(token);
            }
        }
        if decision.arm_timer {
            self.arm_auto_hdr_timer(node, crtc);
        }
        if let Some(grace) = grace.filter(|_| surface_has_no_metadata_timer(self, node, crtc)) {
            self.arm_metadata_timer(node, crtc, grace);
        }

        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        match decision.change {
            None => {}
            Some(ContentChange::Switch(target, reason)) => self.request_color_state(node, crtc, target, reason),
            Some(ContentChange::Metadata(target)) => {
                // A new HDR_OUTPUT_METADATA blob is a modeset: rate-limit content-driven ones.
                let now = Instant::now();
                match surface.color.content_change_delay(now) {
                    Some(delay) => {
                        if surface.color.metadata_timer.is_none() {
                            self.arm_metadata_timer(node, crtc, delay);
                        }
                    }
                    None => {
                        surface.color.last_content_change = Some(now);
                        self.request_color_state(node, crtc, target, ColorChangeReason::Content);
                    }
                }
            }
            Some(ContentChange::Mapping(target)) => {
                self.request_color_state(node, crtc, target, ColorChangeReason::Config)
            }
        }
    }

    /// Sets or clears [`OutputColor::hold`] on the outputs named (every output of the primary
    /// device if `outputs` is empty); names that match no output are ignored.
    ///
    /// Setting it also cancels a running `hdr = "auto"` fall-back timer: the timeout counts from
    /// the moment the content went away as seen by the user, so after the release the next render
    /// starts it afresh instead of switching the output a moment after the frozen picture is gone.
    /// A release schedules a repaint, after which [`Skarn::update_auto_hdr`] decides as usual.
    #[allow(dead_code)] // Called by the screenshot tool's freeze (SHOT.4, SHOT.7).
    pub(crate) fn set_color_hold(&mut self, outputs: &[String], hold: bool) {
        let primary = self.backend.primary_node;
        let mut released = Vec::new();
        let mut cancelled = Vec::new();
        for (node, device) in &mut self.backend.devices {
            for surface in device.surfaces.values_mut() {
                let name = surface.output.name();
                let chosen = if outputs.is_empty() {
                    *node == primary
                } else {
                    outputs.contains(&name)
                };
                if !chosen || surface.color.hold == hold {
                    continue;
                }
                surface.color.hold = hold;
                debug!(output = name, hold, "colour hold changed");
                if hold {
                    cancelled.extend(surface.color.auto_timer.take());
                } else {
                    released.push(surface.output.clone());
                }
            }
        }
        for token in cancelled {
            self.handle.remove(token);
        }
        for output in released {
            self.schedule_repaint_output(&output);
        }
    }

    /// Arms the timer that looks at the content metadata again after `delay`: a coalesced
    /// change is applied then, and metadata whose content is gone is dropped.
    fn arm_metadata_timer(&mut self, node: DrmNode, crtc: crtc::Handle, delay: Duration) {
        let timer = Timer::from_duration(delay);
        let inserted = self.handle.insert_source(timer, move |_, _, state| {
            state.metadata_timer_expired(node, crtc);
            TimeoutAction::Drop
        });
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        match inserted {
            Ok(token) => {
                surface.color.metadata_timer = Some(token);
                debug!(output = surface.output.name(), ?delay, "HDR metadata timer armed");
            }
            Err(err) => error!(output = surface.output.name(), "failed to arm the metadata timer: {err}"),
        }
    }

    /// The metadata timer fired: apply whatever metadata the content wants now.
    fn metadata_timer_expired(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        surface.color.metadata_timer = None;
        // The interval has passed (timers never fire early by more than the clock granularity);
        // do not let a rounding error re-arm the timer instead of applying the change.
        surface.color.last_content_change = None;
        self.update_auto_hdr(node, crtc);
    }

    fn arm_auto_hdr_timer(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        let timeout = surface.color.auto_hdr_timeout;
        let output_name = surface.output.name();
        let timer = Timer::from_duration(timeout);
        match self.handle.insert_source(timer, move |_, _, state| {
            state.auto_hdr_expired(node, crtc);
            TimeoutAction::Drop
        }) {
            Ok(token) => {
                if let Some(surface) = self
                    .backend
                    .devices
                    .get_mut(&node)
                    .and_then(|device| device.surfaces.get_mut(&crtc))
                {
                    surface.color.auto_timer = Some(token);
                }
                debug!(output = output_name, ?timeout, "no HDR content visible, SDR fall-back timer armed");
            }
            Err(err) => error!(output = output_name, "failed to arm the auto-HDR timer: {err}"),
        }
    }

    /// The `hdr = "auto"` timer fired: back to SDR unless HDR content came back meanwhile or the
    /// output is held ([`OutputColor::hold`]).
    fn auto_hdr_expired(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        // Cleared before the hold check: the next decision after the release must be free to arm
        // a new timer.
        surface.color.auto_timer = None;
        if surface.color.hold || surface.color.effective_mode() != ColorMode::Auto || surface.color.hdr_content {
            return;
        }
        if surface.color.current_target().is_hdr() {
            let target = surface.color.sdr_state();
            self.request_color_state(node, crtc, target, ColorChangeReason::Auto);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{Chromaticity, Luminance, TransferFunction};

    fn config(mode: ColorMode) -> OutputConfig {
        OutputConfig {
            hdr: mode,
            ..OutputConfig::default()
        }
    }

    fn capable_caps() -> HdrCapabilities {
        HdrCapabilities {
            pq: true,
            hlg: false,
            bt2020_rgb: true,
            max_luminance: Some(1015.0),
            max_fall: Some(265.0),
            min_luminance: Some(0.00016),
        }
    }

    fn capable(mode: ColorMode) -> OutputColor {
        OutputColor::new(
            &config(mode),
            capable_caps(),
            Some(Primaries::DISPLAY_P3),
            Some(ConnectorColorProps::fake()),
            true,
            true,
            Fourcc::Abgr2101010,
            false,
        )
    }

    #[test]
    fn blob_layout_matches_the_kernel_struct() {
        let metadata = HdrOutputMetadata {
            metadata_type: 0,
            hdmi_metadata_type1: HdrMetadataInfoframe {
                eotf: HDMI_EOTF_SMPTE_ST2084,
                metadata_type: 0,
                display_primaries: [[1, 2], [3, 4], [5, 6]],
                white_point: [7, 8],
                max_display_mastering_luminance: 1015,
                min_display_mastering_luminance: 2,
                max_cll: 1015,
                max_fall: 265,
            },
        };
        let blob = metadata.to_blob();
        assert_eq!(blob.len(), 32);
        assert_eq!(&blob[0..4], &[0, 0, 0, 0]);
        assert_eq!(blob[4], 2);
        assert_eq!(blob[5], 0);
        assert_eq!(u16::from_ne_bytes([blob[6], blob[7]]), 1);
        assert_eq!(u16::from_ne_bytes([blob[16], blob[17]]), 6);
        assert_eq!(u16::from_ne_bytes([blob[18], blob[19]]), 7);
        assert_eq!(u16::from_ne_bytes([blob[22], blob[23]]), 1015);
        assert_eq!(u16::from_ne_bytes([blob[24], blob[25]]), 2);
        assert_eq!(u16::from_ne_bytes([blob[26], blob[27]]), 1015);
        assert_eq!(u16::from_ne_bytes([blob[28], blob[29]]), 265);
        assert_eq!(&blob[30..32], &[0, 0]);
        assert_eq!(HdrOutputMetadata::from_blob(&blob), Some(metadata));
        assert_eq!(HdrOutputMetadata::from_blob(&blob[..10]), None);
    }

    #[test]
    fn metadata_from_state_encodes_units() {
        let mastering = MasteringDisplay {
            primaries: Primaries::BT2020,
            min_luminance: 0.0001,
            max_luminance: 4000.0,
        };
        let state = OutputColorState::hdr(Some(mastering), Some(1234.0), Some(400.0), 203.0, SdrTransfer::Gamma22);
        let frame = HdrOutputMetadata::from_state(&state).hdmi_metadata_type1;
        assert_eq!(frame.eotf, HDMI_EOTF_SMPTE_ST2084);
        assert_eq!(frame.display_primaries[0], [35400, 14600]); // 0.708, 0.292
        assert_eq!(frame.display_primaries[1], [8500, 39850]); // 0.170, 0.797
        assert_eq!(frame.display_primaries[2], [6550, 2300]); // 0.131, 0.046
        assert_eq!(frame.white_point, [15635, 16450]); // D65
        assert_eq!(frame.max_display_mastering_luminance, 4000);
        assert_eq!(frame.min_display_mastering_luminance, 1);
        assert_eq!(frame.max_cll, 1234);
        assert_eq!(frame.max_fall, 400);
        assert_eq!(encode_chromaticity(1.0), 0xC350);
        assert_eq!(encode_luminance(70_000.0), u16::MAX);
        // Unknown light levels are 0.
        let state = OutputColorState::hdr(None, None, None, 203.0, SdrTransfer::Srgb);
        let frame = HdrOutputMetadata::from_state(&state).hdmi_metadata_type1;
        assert_eq!(frame.max_cll, 0);
        assert_eq!(frame.max_fall, 0);
        assert_eq!(frame.display_primaries[0], [35400, 14600]);
    }

    #[test]
    fn capability_gate() {
        let mut caps = capable_caps();
        let color = capable(ColorMode::Hdr);
        assert!(color.hdr_capable);
        assert!(color.desired_state().is_hdr());

        caps.bt2020_rgb = false;
        let color = OutputColor::new(&config(ColorMode::Hdr), caps, None, Some(ConnectorColorProps::fake()), true, true, Fourcc::Argb8888, false);
        assert!(!color.hdr_capable);
        assert!(!color.desired_state().is_hdr());

        let color = OutputColor::new(&config(ColorMode::Hdr), capable_caps(), None, None, true, true, Fourcc::Argb8888, false);
        assert!(!color.hdr_capable, "connector properties are required");
        let color = OutputColor::new(&config(ColorMode::Hdr), capable_caps(), None, Some(ConnectorColorProps::fake()), false, true, Fourcc::Argb8888, false);
        assert!(!color.hdr_capable, "fp16 plane support is required");
        let color = OutputColor::new(&config(ColorMode::Hdr), capable_caps(), None, Some(ConnectorColorProps::fake()), true, true, Fourcc::Argb8888, true);
        assert!(!color.hdr_capable, "SKARN_DISABLE_HDR wins");
    }

    /// The night light is the one step after composition that could reach real HDR content,
    /// and by default it does not: an output showing such content is presented as composed.
    #[test]
    fn the_night_light_leaves_real_hdr_content_exact() {
        use crate::color::math::{presentation, white_gains, Conversion, NO_TINT};

        let mut color = capable(ColorMode::Hdr);
        color.state = color.hdr_state();
        assert!(color.state.is_hdr());
        // No night light: nothing to resolve, with or without HDR content.
        assert!(color.presentation(false).is_identity());
        assert!(color.presentation(true).is_identity());

        color.night = Some(Night { kelvin: 3000.0, over_hdr: false });
        // SDR content alone on the HDR display: warmed, in the display's own primaries.
        let warm = color.presentation(false);
        assert_eq!(warm.tint, white_gains(3000.0, &color.state.description.primaries));
        assert!(warm.tint[2] < 0.5 && warm.brightness == 1.0, "{warm:?}");
        // Real HDR content on screen: the identity, every bit of every pixel as composed (and
        // so still free to be scanned out directly).
        let exact = color.presentation(true);
        assert_eq!(exact, Presentation { brightness: 1.0, tint: NO_TINT });
        assert!(exact.is_identity());
        assert_eq!(presentation(&color.state, exact.brightness, exact.tint), Conversion::IDENTITY);
        // And so at every temperature.
        for kelvin in [1700.0, 2500.0, 4000.0, 6499.0] {
            color.night = Some(Night { kelvin, over_hdr: false });
            assert!(color.presentation(true).is_identity(), "{kelvin}");
            assert!(!color.presentation(false).is_identity(), "{kelvin}");
        }

        // Only `hdr = true` warms it.
        color.night = Some(Night { kelvin: 3000.0, over_hdr: true });
        assert_eq!(color.presentation(true), warm);

        // The output's own brightness is a control of the whole display, not of SDR content: it
        // stays, alone.
        color.night = Some(Night { kelvin: 3000.0, over_hdr: false });
        color.brightness = 0.5;
        assert_eq!(color.presentation(true), Presentation { brightness: 0.5, tint: NO_TINT });
        assert_eq!(color.presentation(false), Presentation { brightness: 0.5, tint: warm.tint });
    }

    /// The rule for HDR: an ICC profile is the encoding of the SDR framebuffer and no part of
    /// the HDR state, so nothing shown in HDR mode is converted differently because of it.
    #[test]
    fn an_icc_profile_is_the_sdr_encoding_and_no_part_of_the_hdr_state() {
        use crate::color::{
            math::{conversion, presentation},
            TransferFunction,
        };
        let path = crate::color::icc::tests::written("hdr-state", &Primaries::DISPLAY_P3, 2.4);
        let plain = capable(ColorMode::Hdr);
        let mut cfg = config(ColorMode::Hdr);
        cfg.icc_profile = Some(path.to_string_lossy().into_owned());
        let mut profiled = capable(ColorMode::Hdr);
        profiled.apply_config(&cfg);
        assert!(profiled.profile.is_some());

        // SDR mode: the monitor's primaries and curve, and SDR as before in everything else.
        let sdr = profiled.sdr_state();
        assert_eq!(sdr.description.primaries, Primaries::DISPLAY_P3);
        assert_eq!(sdr.description.transfer, TransferFunction::Bt1886);
        assert_eq!(
            ImageDescription {
                primaries: Primaries::SRGB,
                transfer: TransferFunction::Srgb,
                ..sdr.description
            },
            ImageDescription::SDR_SRGB
        );
        assert!(!sdr.is_hdr() && !sdr.hdr_display);
        assert_eq!(
            OutputColorState {
                description: ImageDescription::SDR_SRGB,
                ..sdr
            },
            plain.sdr_state()
        );

        // HDR mode: the very same state, hence the same conversion of every source and the same
        // final resolve, bit for bit.
        assert_eq!(profiled.hdr_state(), plain.hdr_state());
        assert_eq!(profiled.desired_state(), plain.desired_state());
        let hlg = ImageDescription {
            transfer: TransferFunction::Hlg,
            luminance: crate::color::Luminance::HLG,
            ..ImageDescription::HDR_PQ_BT2020
        };
        for source in [
            ImageDescription::HDR_PQ_BT2020,
            hlg,
            ImageDescription::WINDOWS_SCRGB,
            ImageDescription::SDR_SRGB,
        ] {
            assert_eq!(
                conversion(&source, &profiled.hdr_state()),
                conversion(&source, &plain.hdr_state()),
                "{source}"
            );
        }
        assert!(conversion(&ImageDescription::HDR_PQ_BT2020, &profiled.hdr_state()).is_identity());
        assert_eq!(
            presentation(&profiled.hdr_state(), 0.5, [1.0, 0.8, 0.6]),
            presentation(&plain.hdr_state(), 0.5, [1.0, 0.8, 0.6])
        );

        // The profile ends with the setting, and a file that is none leaves the monitor sRGB.
        profiled.apply_config(&config(ColorMode::Hdr));
        assert!(profiled.profile.is_none());
        assert_eq!(profiled.sdr_state(), plain.sdr_state());
        std::fs::write(&path, b"nothing of the kind").unwrap();
        profiled.apply_config(&cfg);
        assert!(profiled.profile.is_none());
        assert_eq!(profiled.sdr_state(), plain.sdr_state());
        cfg.icc_profile = Some("monitor.icc".into());
        profiled.apply_config(&cfg);
        assert!(profiled.profile.is_none());
    }

    #[test]
    fn hdr_state_uses_display_values_then_content_metadata() {
        let mut color = capable(ColorMode::Hdr);
        let state = color.hdr_state();
        let mastering = state.description.mastering.expect("mastering");
        assert_eq!(mastering.primaries, Primaries::DISPLAY_P3);
        assert!((mastering.max_luminance - 1015.0).abs() < 0.01);
        assert!((mastering.min_luminance - 0.00016).abs() < 1e-6);
        assert_eq!(state.description.max_cll, Some(1015.0));
        assert_eq!(state.description.max_fall, Some(265.0));
        assert_eq!(state.sdr_white, OutputColorState::DEFAULT_SDR_WHITE);

        // Config overrides.
        let mut cfg = config(ColorMode::Hdr);
        cfg.max_luminance = Some(800.0);
        cfg.max_fall = Some(300.0);
        cfg.sdr_white = 250.0;
        color.apply_config(&cfg);
        let state = color.hdr_state();
        assert_eq!(state.description.mastering.map(|m| m.max_luminance), Some(800.0));
        assert_eq!(state.description.max_fall, Some(300.0));
        assert_eq!(state.sdr_white, 250.0);

        // Fullscreen HDR content with its own mastering metadata wins.
        let content_mastering = MasteringDisplay {
            primaries: Primaries {
                red: Chromaticity::new(0.7, 0.3),
                green: Chromaticity::new(0.2, 0.7),
                blue: Chromaticity::new(0.15, 0.05),
                white: Chromaticity::new(0.3127, 0.3290),
            },
            min_luminance: 0.0005,
            max_luminance: 4000.0,
        };
        let content = ImageDescription {
            transfer: TransferFunction::Pq,
            primaries: Primaries::BT2020,
            luminance: Luminance::PQ,
            mastering: Some(content_mastering),
            max_cll: Some(3000.0),
            max_fall: None,
        };
        let start = Instant::now();
        color.set_fullscreen_content(Some(content), start);
        let state = color.hdr_state();
        assert_eq!(state.description.mastering, Some(content_mastering));
        assert_eq!(state.description.max_cll, Some(3000.0));
        assert_eq!(state.description.max_fall, None);
        // The description keeps the PQ span; the display range lives in `mastering` only.
        assert_eq!(state.description.luminance.max, Luminance::PQ.max);
        // While that content shows nothing is waiting, however long it shows.
        assert_eq!(color.content_gone_since, None);
        assert_eq!(color.expire_content_metadata(start + Duration::from_secs(3600)), None);
        assert_eq!(color.hdr_state(), state);

        // SDR fullscreen content, none, or HDR content without metadata: what was adopted is
        // kept for the grace (looking away from a game for a moment must not cost a modeset),
        // counted from the first render without it.
        color.state_applied(state);
        let gone = start + Duration::from_secs(10);
        color.set_fullscreen_content(Some(ImageDescription::SDR_SRGB), gone);
        assert_eq!(color.hdr_state().description.mastering, Some(content_mastering));
        color.set_fullscreen_content(None, gone + Duration::from_secs(1));
        color.set_fullscreen_content(Some(ImageDescription::HDR_PQ_BT2020), gone + Duration::from_secs(2));
        assert_eq!(color.content_gone_since, Some(gone));
        assert_eq!(color.hdr_state().description.max_cll, Some(3000.0));
        assert!(!metadata_differs(&color.hdr_state(), &state));

        // Back in SDR the adopted metadata is forgotten: the display values return.
        color.state_applied(color.sdr_state());
        assert_eq!((color.content_metadata, color.content_gone_since), (None, None));
        assert_eq!(color.hdr_state().description.mastering.map(|m| m.max_luminance), Some(800.0));
        assert!(metadata_differs(&color.hdr_state(), &state));
        assert!(!metadata_differs(&color.sdr_state(), &color.sdr_state()));
        assert!(metadata_differs(&color.sdr_state(), &state));
    }

    /// A game's metadata on an HDR display, then the game is gone: after the grace the display
    /// is told its own values again, with exactly the blob it had before the game.
    #[test]
    fn content_metadata_goes_back_to_the_display_s_when_its_content_is_gone() {
        let game = ImageDescription {
            mastering: Some(MasteringDisplay {
                primaries: Primaries::BT2020,
                min_luminance: 0.001,
                max_luminance: 4000.0,
            }),
            max_cll: Some(4000.0),
            ..ImageDescription::HDR_PQ_BT2020
        };
        let secs = Duration::from_secs;
        let start = Instant::now();
        let mut color = capable(ColorMode::Hdr);
        let own = color.hdr_state();
        color.state_applied(own);
        assert_eq!(color.auto_hdr_timeout, secs(3));

        color.set_fullscreen_content(Some(game), start);
        let with_game = color.hdr_state();
        assert!(metadata_differs(&with_game, &own));
        assert_eq!(content_decision(&color).change, Some(ContentChange::Metadata(with_game)));
        color.state_applied(with_game);

        // The game goes behind another window: nothing for three seconds, and the timer is
        // told how long is left.
        color.set_fullscreen_content(None, start + secs(60));
        assert_eq!(color.expire_content_metadata(start + secs(60)), Some(secs(3)));
        assert_eq!(color.expire_content_metadata(start + secs(62)), Some(secs(1)));
        assert_eq!(content_decision(&color).change, None);
        // It comes back in time: nothing ever changed, and nothing is waiting.
        color.set_fullscreen_content(Some(game), start + secs(62));
        assert_eq!(color.expire_content_metadata(start + secs(100)), None);
        assert_eq!(color.hdr_state(), with_game);
        assert_eq!(content_decision(&color).change, None);

        // It closes. Another HDR window without metadata of its own takes the output (an scRGB
        // game carries none): it is not shown by what the last one said for longer than the
        // grace. A timer that fires a hair early still counts.
        color.set_fullscreen_content(Some(ImageDescription::WINDOWS_SCRGB), start + secs(200));
        assert_eq!(color.expire_content_metadata(start + secs(201)), Some(secs(2)));
        assert_eq!(color.hdr_state(), with_game);
        assert_eq!(color.expire_content_metadata(start + secs(203) - Duration::from_micros(300)), None);
        assert_eq!((color.content_metadata, color.content_gone_since), (None, None));
        assert_eq!(color.hdr_state(), own);
        assert!(!metadata_differs(&color.hdr_state(), &own));
        assert_eq!(content_decision(&color).change, Some(ContentChange::Metadata(own)));
        color.state_applied(own);
        assert_eq!(content_decision(&color).change, None);
        assert_eq!(color.expire_content_metadata(start + secs(999)), None);

        // `auto_hdr_timeout = 0`: at the first render without the content.
        let mut cfg = config(ColorMode::Hdr);
        cfg.auto_hdr_timeout = 0.0;
        color.apply_config(&cfg);
        color.set_fullscreen_content(Some(game), start + secs(300));
        color.set_fullscreen_content(None, start + secs(301));
        assert_eq!(color.expire_content_metadata(start + secs(301)), None);
        assert_eq!(color.hdr_state(), own);
    }

    /// `sdr_saturation` is part of the SDR mapping: it reaches the state the renderer converts
    /// with, in HDR mode only, and is nothing the display is told. A change of it is a change of
    /// mapping (a full frame), never of the metadata (a modeset).
    #[test]
    fn the_saturation_is_a_mapping_and_never_metadata() {
        let mut color = capable(ColorMode::Hdr);
        let exact = color.hdr_state();
        assert_eq!((exact.sdr_saturation, exact.hdr_display), (1.0, true));
        color.state_applied(exact);
        assert_eq!(content_decision(&color).change, None);

        let mut cfg = config(ColorMode::Hdr);
        cfg.sdr_saturation = 1.4;
        color.apply_config(&cfg);
        let vivid = color.hdr_state();
        assert_eq!(vivid, exact.with_sdr_saturation(1.4));
        assert!(!metadata_differs(&vivid, &exact));
        assert_eq!(HdrOutputMetadata::from_state(&vivid).to_blob(), HdrOutputMetadata::from_state(&exact).to_blob());
        assert_eq!(content_decision(&color).change, Some(ContentChange::Mapping(vivid)));
        assert!(describe_state(&vivid).contains("sdr_saturation 1.4"));
        // The SDR state keeps it with the rest of the mapping and is no HDR display: the
        // conversion reads it for neither.
        let sdr = color.sdr_state();
        assert_eq!((sdr.sdr_saturation, sdr.hdr_display, sdr.is_hdr()), (1.4, false, false));
        assert!(sdr.is_passthrough(&ImageDescription::SDR_SRGB));
    }

    /// The two cases the grace is not counted in: a held output (the screenshot's frozen
    /// picture) changes nothing until it is released, and an `auto` output without HDR content
    /// is about to go back to SDR, which forgets the metadata in the same modeset.
    #[test]
    fn content_metadata_waits_for_a_hold_and_for_the_way_back_to_sdr() {
        let game = ImageDescription {
            max_cll: Some(4000.0),
            ..ImageDescription::HDR_PQ_BT2020
        };
        let secs = Duration::from_secs;
        let start = Instant::now();

        let mut held = capable(ColorMode::Hdr);
        held.state_applied(held.hdr_state());
        held.set_fullscreen_content(Some(game), start);
        held.set_fullscreen_content(None, start + secs(1));
        held.hold = true;
        assert_eq!(held.expire_content_metadata(start + secs(60)), None);
        assert_eq!(held.content_metadata, Some(game));
        held.hold = false;
        assert_eq!(held.expire_content_metadata(start + secs(60)), None);
        assert_eq!(held.content_metadata, None);

        let mut auto = capable(ColorMode::Auto);
        auto.hdr_content = true;
        auto.state_applied(auto.hdr_state());
        auto.set_fullscreen_content(Some(game), start);
        auto.set_fullscreen_content(None, start + secs(1));
        // No HDR content left: the fall-back timer's business.
        auto.hdr_content = false;
        assert_eq!(auto.expire_content_metadata(start + secs(60)), None);
        assert_eq!(auto.content_metadata, Some(game));
        auto.state_applied(auto.sdr_state());
        assert_eq!((auto.content_metadata, auto.content_gone_since), (None, None));
        // Another HDR window is still visible: the output stays in HDR, so the grace counts.
        let mut auto = capable(ColorMode::Auto);
        auto.hdr_content = true;
        auto.state_applied(auto.hdr_state());
        auto.set_fullscreen_content(Some(game), start);
        auto.set_fullscreen_content(None, start + secs(1));
        assert_eq!(auto.expire_content_metadata(start + secs(2)), Some(secs(2)));
        assert_eq!(auto.expire_content_metadata(start + secs(4)), None);
        assert_eq!(auto.content_metadata, None);
    }

    #[test]
    fn content_metadata_changes_are_coalesced() {
        let mut color = capable(ColorMode::Hdr);
        let start = Instant::now();
        // No previous change: apply at once.
        assert_eq!(color.content_change_delay(start), None);
        color.last_content_change = Some(start);
        let remaining = color
            .content_change_delay(start + Duration::from_millis(200))
            .expect("a change 200 ms later waits");
        assert!(remaining > Duration::from_millis(790) && remaining <= Duration::from_millis(800), "{remaining:?}");
        assert_eq!(color.content_change_delay(start + METADATA_COALESCE), None);
        assert_eq!(color.content_change_delay(start + METADATA_COALESCE * 2), None);
        // A clock that appears to go backwards is treated as "just changed".
        assert_eq!(
            color.content_change_delay(start - Duration::from_millis(1)),
            Some(METADATA_COALESCE)
        );
        // Leaving HDR clears the history.
        color.state_applied(color.sdr_state());
        assert_eq!(color.last_content_change, None);
    }

    #[test]
    fn auto_mode_follows_content_and_override() {
        let mut color = capable(ColorMode::Auto);
        assert_eq!(color.effective_mode(), ColorMode::Auto);
        assert!(!color.desired_state().is_hdr());
        color.hdr_content = true;
        assert!(color.desired_state().is_hdr());
        // Once in HDR it stays there until the timer requests SDR.
        color.state = color.hdr_state();
        color.hdr_content = false;
        assert!(color.desired_state().is_hdr());
        color.pending = Some(PendingColorState {
            target: color.sdr_state(),
            reason: ColorChangeReason::Auto,
        });
        assert!(!color.desired_state().is_hdr());
        assert!(!color.wants_hdr());

        // The toggle override wins until the config is re-applied.
        color.pending = None;
        color.state = color.sdr_state();
        color.override_mode = Some(ColorMode::Hdr);
        assert_eq!(color.effective_mode(), ColorMode::Hdr);
        assert!(color.desired_state().is_hdr());
        color.apply_config(&config(ColorMode::Sdr));
        assert_eq!(color.override_mode, None);
        assert!(!color.desired_state().is_hdr());
    }

    /// A real calloop token for `auto_timer` (the decision only looks at whether there is one).
    fn timer_token(event_loop: &smithay::reexports::calloop::EventLoop<'static, ()>) -> RegistrationToken {
        event_loop
            .handle()
            .insert_source(Timer::from_duration(Duration::from_secs(60)), |_, _, _| TimeoutAction::Drop)
            .expect("timer")
    }

    /// Every situation `content_decision` acts on, first without the hold (today's decisions),
    /// then with it (nothing at all).
    #[test]
    fn hold_suspends_content_decisions() {
        let event_loop = smithay::reexports::calloop::EventLoop::<()>::try_new().expect("event loop");
        let check = |color: &mut OutputColor, expected: ContentDecision| {
            color.hold = false;
            assert_eq!(content_decision(color), expected);
            color.hold = true;
            assert_eq!(content_decision(color), ContentDecision::default());
        };

        // auto: HDR content appears on an SDR output.
        let mut color = capable(ColorMode::Auto);
        color.hdr_content = true;
        let hdr = color.hdr_state();
        check(
            &mut color,
            ContentDecision {
                change: Some(ContentChange::Switch(hdr, ColorChangeReason::Auto)),
                ..ContentDecision::default()
            },
        );

        // auto: the HDR content went away, the fall-back timer is armed.
        let mut color = capable(ColorMode::Auto);
        color.state = color.hdr_state();
        check(
            &mut color,
            ContentDecision {
                arm_timer: true,
                ..ContentDecision::default()
            },
        );
        // Armed already: nothing more.
        color.auto_timer = Some(timer_token(&event_loop));
        check(&mut color, ContentDecision::default());
        // The HDR content came back: the timer is cancelled.
        color.hdr_content = true;
        check(
            &mut color,
            ContentDecision {
                cancel_timer: true,
                ..ContentDecision::default()
            },
        );

        // on: an SDR output (after a failure was forgotten, say) is switched to HDR.
        let mut color = capable(ColorMode::Hdr);
        let hdr = color.hdr_state();
        check(
            &mut color,
            ContentDecision {
                change: Some(ContentChange::Switch(hdr, ColorChangeReason::Config)),
                ..ContentDecision::default()
            },
        );
        // A failed HDR state is not retried.
        color.failed = Some(hdr);
        check(&mut color, ContentDecision::default());

        // Metadata change: fullscreen content with its own mastering metadata on an HDR output.
        let mut color = capable(ColorMode::Hdr);
        color.state = color.hdr_state();
        check(&mut color, ContentDecision::default());
        color.set_fullscreen_content(
            Some(ImageDescription {
                mastering: Some(MasteringDisplay {
                    primaries: Primaries::BT2020,
                    min_luminance: 0.001,
                    max_luminance: 4000.0,
                }),
                max_cll: Some(3000.0),
                ..ImageDescription::HDR_PQ_BT2020
            }),
            Instant::now(),
        );
        let target = color.hdr_state();
        check(
            &mut color,
            ContentDecision {
                change: Some(ContentChange::Metadata(target)),
                ..ContentDecision::default()
            },
        );

        // Same blob, another SDR mapping.
        let mut color = capable(ColorMode::Hdr);
        color.state = color.hdr_state();
        color.sdr_white = 250.0;
        let target = color.hdr_state();
        check(
            &mut color,
            ContentDecision {
                change: Some(ContentChange::Mapping(target)),
                ..ContentDecision::default()
            },
        );

        // An output that cannot do HDR decides nothing, held or not.
        let mut color = OutputColor::new(&config(ColorMode::Auto), capable_caps(), None, None, true, true, Fourcc::Argb8888, false);
        color.hdr_content = true;
        check(&mut color, ContentDecision::default());
    }

    #[test]
    fn display_peak_follows_the_mode() {
        let mut color = capable(ColorMode::Hdr);
        // SDR: the user saw HDR clipped, whatever the display can do.
        assert_eq!(color.display_peak(), DEFAULT_MAX_LUMINANCE);
        color.state = color.hdr_state();
        assert_eq!(color.display_peak(), 1015.0);
        // The configured maximum overrides the EDID one.
        let mut cfg = config(ColorMode::Hdr);
        cfg.max_luminance = Some(600.0);
        color.apply_config(&cfg);
        assert_eq!(color.display_peak(), 600.0);
        // Neither: the default.
        let mut caps = capable_caps();
        caps.max_luminance = None;
        let mut color = OutputColor::new(&config(ColorMode::Hdr), caps, None, Some(ConnectorColorProps::fake()), true, true, Fourcc::Argb8888, false);
        color.state = color.hdr_state();
        assert_eq!(color.display_peak(), DEFAULT_MAX_LUMINANCE);
    }

    #[test]
    fn invalid_config_values_fall_back() {
        let mut color = capable(ColorMode::Sdr);
        let mut cfg = config(ColorMode::Sdr);
        cfg.sdr_white = -5.0;
        cfg.auto_hdr_timeout = f32::NAN;
        cfg.max_luminance = Some(0.0);
        color.apply_config(&cfg);
        assert_eq!(color.sdr_white, OutputColorState::DEFAULT_SDR_WHITE);
        assert_eq!(color.auto_hdr_timeout, Duration::from_secs(3));
        assert_eq!(color.max_luminance, None);
        for saturation in [f32::NAN, -0.5, 2.5] {
            cfg.sdr_saturation = saturation;
            color.apply_config(&cfg);
            assert_eq!(color.sdr_saturation, 1.0, "{saturation}");
        }
        assert!(describe_state(&color.sdr_state()).starts_with("SDR (sRGB"));
        assert!(describe_state(&color.hdr_state()).starts_with("HDR"));
        assert!(color.describe_capabilities().contains("hdr_capable=true"));
    }

    #[test]
    fn failed_hdr_blocks_every_hdr_target() {
        let mut color = capable(ColorMode::Auto);
        assert!(!color.is_failed(&color.hdr_state()));
        // A failed HDR state blocks HDR with other metadata too, but not SDR.
        let content = ImageDescription {
            mastering: Some(MasteringDisplay {
                primaries: Primaries::BT2020,
                min_luminance: 0.001,
                max_luminance: 4000.0,
            }),
            ..ImageDescription::HDR_PQ_BT2020
        };
        color.failed = Some(color.hdr_state());
        color.set_fullscreen_content(Some(content), Instant::now());
        assert_ne!(color.hdr_state(), color.failed.expect("failed"));
        assert!(color.is_failed(&color.hdr_state()));
        assert!(!color.is_failed(&color.sdr_state()));
        // A failed SDR state only blocks that exact state.
        let mut sdr = color.sdr_state();
        color.failed = Some(sdr);
        assert!(color.is_failed(&sdr));
        sdr.sdr_white += 1.0;
        assert!(!color.is_failed(&sdr));
        assert!(!color.is_failed(&color.hdr_state()));
        // A successful change and a config reload forget it.
        color.state_applied(color.hdr_state());
        assert_eq!(color.failed, None);
        color.failed = Some(color.hdr_state());
        color.apply_config(&config(ColorMode::Auto));
        assert_eq!(color.failed, None);
    }

    #[test]
    fn transient_errors_are_not_failures() {
        assert!(commit_error_is_transient(&io::Error::from(io::ErrorKind::PermissionDenied)));
        assert!(!commit_error_is_transient(&io::Error::from(io::ErrorKind::InvalidInput)));
        assert!(!commit_error_is_transient(&io::Error::other("rejected")));
        use smithay::backend::drm::{compositor::FrameError, DrmError};
        assert!(format_error_is_transient(&FrameError::DrmError(DrmError::DeviceInactive)));
        assert!(!format_error_is_transient(&FrameError::DrmError(DrmError::NoPlane)));
        assert_eq!(ColorChangeReason::Fallback.to_string(), "fallback");
    }

    #[test]
    fn nvidia_vrr_defaults_to_ten_bit_hdr_and_explicit_preferences_win() {
        let fp16 = vec![Fourcc::Abgr16161616f, Fourcc::Xbgr16161616f, Fourcc::Abgr2101010];
        let ten_bit = vec![Fourcc::Abgr2101010, Fourcc::Abgr16161616f, Fourcc::Xbgr16161616f];
        assert_eq!(hdr_formats(None, true), ten_bit);
        assert_eq!(hdr_formats(None, false), fp16);
        for nvidia_vrr in [false, true] {
            assert_eq!(hdr_formats(Some(true), nvidia_vrr), ten_bit);
            assert_eq!(hdr_formats(Some(false), nvidia_vrr), fp16);
        }
    }

    #[test]
    fn explicit_modifiers_skip_invalid() {
        let formats: FormatSet = [
            smithay::backend::allocator::Format {
                code: Fourcc::Abgr16161616f,
                modifier: Modifier::Linear,
            },
            smithay::backend::allocator::Format {
                code: Fourcc::Abgr16161616f,
                modifier: Modifier::Invalid,
            },
            smithay::backend::allocator::Format {
                code: Fourcc::Argb8888,
                modifier: Modifier::Linear,
            },
        ]
        .into_iter()
        .collect();
        assert_eq!(explicit_modifiers(&formats, Fourcc::Abgr16161616f), vec![Modifier::Linear]);
        assert!(explicit_modifiers(&formats, Fourcc::Xbgr16161616f).is_empty());
        assert!(is_fp16(Fourcc::Xbgr16161616f));
        assert!(!is_fp16(Fourcc::Abgr2101010));
    }
}
