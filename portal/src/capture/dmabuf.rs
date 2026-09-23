//! dma-bufs: GBM buffers on the capture's render node, which Skarn renders captures into and
//! PipeWire hands to consumers without a copy.
//!
//! A capture session names the device its dma-bufs must be allocated on (`dmabuf_device`, a
//! `dev_t`) and the layouts it renders into, each with its modifiers. The portal opens the render
//! node of that device with GBM ([`Devices`], once per device for the process's lifetime), and a
//! stream that negotiated dma-bufs allocates its PipeWire buffers there: one buffer object each,
//! whose planes' fds go to PipeWire and, as a `wl_buffer` made through
//! `zwp_linux_buffer_params_v1.create`, to Skarn ([`DmabufBuffer::import`]). That import is
//! answered asynchronously; a buffer is captured into only once Skarn sent `created`. Never
//! `create_immed`: Skarn answers a failed immediate import with a protocol error, which would end
//! the portal's connection.
//!
//! Drivers allocate fewer layouts than they advertise, and not with every usage. NVIDIA's GBM
//! (driver 610) refuses LINEAR together with any usage flag, allocates its block-linear modifiers
//! with RENDERING and picks them whenever a list mixes both, cannot allocate 10-bit layouts at
//! all, and older drivers report INVALID for a buffer they allocated as LINEAR. So every
//! allocation goes down a ladder of attempts ([`allocation_ladder`]), the modifier the driver
//! reports is checked against what was asked for ([`resolve_modifier`]), and streams offer only
//! the layouts and modifiers a small test allocation proved ([`Devices::allocatable`], cached per
//! device). INVALID is never offered, imported or handed on: a buffer allocated with an implicit
//! modifier has a layout nobody else can know, which is also why GBM's implicit-modifier API is
//! never used (on NVIDIA it picks a modifier outside every advertised list).
//!
//! The portal never reads a dma-buf with the CPU: a block-linear one cannot be mapped at all, and
//! even a linear one reads through an uncached mapping at a fraction of memory speed (half a
//! second for a 1080p frame on NVIDIA).
//!
//! `SKARN_PORTAL_FORCE_SHM=1` keeps streams from offering dma-bufs at all.
//! `SKARN_PORTAL_TEST_FAIL_IMPORT=1` fails every import as if Skarn had refused it, which
//! exercises the fallback to shm (`cast.rs`).

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use gbm::{BufferObjectFlags, Format as Fourcc, Modifier};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, Flags, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

use super::CaptureId;
use super::buffers::SlotKey;
use super::constraints::{MOD_INVALID, device_major, device_minor};
use super::shm::fourcc_name;
use crate::media::MediaState;

/// The variable that keeps streams from offering dma-bufs (`SKARN_PORTAL_FORCE_SHM=1`).
pub const FORCE_SHM_ENV: &str = "SKARN_PORTAL_FORCE_SHM";

/// The variable that fails every dma-buf import, for tests of the fallback to shm.
pub const FAIL_IMPORT_ENV: &str = "SKARN_PORTAL_TEST_FAIL_IMPORT";

/// `DRM_FORMAT_MOD_LINEAR`: row after row, a layout every GPU reads.
pub const MOD_LINEAR: u64 = 0;

/// The size of the test allocations that prove a layout: small, and still what drivers treat
/// like any other buffer.
pub const PROBE_SIZE: (u32, u32) = (64, 64);

/// A modifier for the log: LINEAR, INVALID or the hex value (`0x0300000000606014`).
pub fn modifier_name(modifier: u64) -> String {
    match modifier {
        MOD_LINEAR => "LINEAR".into(),
        MOD_INVALID => "INVALID".into(),
        modifier => format!("{modifier:#018x}"),
    }
}

fn modifier_names(modifiers: &[u64]) -> String {
    let names: Vec<String> = modifiers.iter().map(|modifier| modifier_name(*modifier)).collect();
    names.join(", ")
}

/// One attempt of an allocation: the modifiers the driver may choose from, and whether the buffer
/// is asked for with GBM's RENDERING usage or without usage flags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rung {
    pub modifiers: Vec<u64>,
    pub rendering: bool,
}

impl Rung {
    pub fn new(modifiers: &[u64], rendering: bool) -> Self {
        Rung {
            modifiers: modifiers.to_vec(),
            rendering,
        }
    }
}

impl fmt::Display for Rung {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let usage = if self.rendering {
            "with RENDERING"
        } else {
            "without usage flags"
        };
        write!(f, "[{}] {usage}", modifier_names(&self.modifiers))
    }
}

/// The attempts to allocate a buffer with one of `candidates`, in order.
///
/// LINEAR alone goes without usage flags, which NVIDIA's GBM requires. A list with LINEAR and
/// others first tries the others alone with RENDERING (NVIDIA would pick them anyway, and other
/// drivers may pick LINEAR, the slowest layout, from a mixed list), then the whole list with and
/// without RENDERING, and last LINEAR alone without flags.
pub fn allocation_ladder(candidates: &[u64]) -> Vec<Rung> {
    if candidates.is_empty() {
        return Vec::new();
    }
    if candidates == [MOD_LINEAR] {
        return vec![Rung::new(&[MOD_LINEAR], false)];
    }
    let linear = candidates.contains(&MOD_LINEAR);
    let tiled: Vec<u64> = candidates
        .iter()
        .copied()
        .filter(|modifier| *modifier != MOD_LINEAR)
        .collect();
    let mut ladder = Vec::new();
    if linear && !tiled.is_empty() {
        ladder.push(Rung::new(&tiled, true));
    }
    ladder.push(Rung::new(candidates, true));
    ladder.push(Rung::new(candidates, false));
    if linear {
        ladder.push(Rung::new(&[MOD_LINEAR], false));
    }
    ladder
}

/// The modifier of a buffer allocated from `candidates` that the driver reports as `reported`:
/// what the buffer is imported and handed on with.
///
/// Older NVIDIA drivers report INVALID for a buffer they were asked to allocate as LINEAR only;
/// that buffer is linear. Any other modifier outside the list, INVALID included, is a layout
/// Skarn did not offer.
pub fn resolve_modifier(reported: u64, candidates: &[u64]) -> Result<u64, String> {
    if reported == MOD_INVALID && candidates == [MOD_LINEAR] {
        return Ok(MOD_LINEAR);
    }
    if !candidates.contains(&reported) {
        return Err(format!(
            "the driver allocated modifier {} when asked for {}",
            modifier_name(reported),
            modifier_names(candidates)
        ));
    }
    Ok(reported)
}

/// One plane of a dma-buf.
#[derive(Debug)]
pub struct Plane {
    pub fd: OwnedFd,
    /// Where the plane starts in its fd, in bytes.
    pub offset: u32,
    /// Bytes per row.
    pub stride: u32,
}

/// What an [`Allocator`] made.
pub struct Allocation {
    /// The modifier the allocator reports: one of those asked for, or INVALID from a driver that
    /// does not say ([`resolve_modifier`]).
    pub modifier: u64,
    pub planes: Vec<Plane>,
    /// The allocator's own object, kept for as long as the buffer (GBM's buffer object).
    pub owner: Box<dyn Any>,
}

/// Allocates dma-bufs on one device: GBM on a render node, or a stand-in in tests.
pub trait Allocator {
    /// What it is, for the log (`GBM (nvidia) on /dev/dri/renderD128`).
    fn describe(&self) -> String;

    /// How many planes a buffer of `fourcc` with `modifier` has, if the allocator knows.
    fn plane_count(&self, fourcc: u32, modifier: u64) -> Option<u32>;

    /// Allocates a `width` × `height` buffer of `fourcc` with one of `modifiers`, asked for with
    /// RENDERING usage when `rendering` and without usage flags otherwise.
    fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
        rendering: bool,
    ) -> io::Result<Allocation>;
}

/// The device the dma-bufs of some captures are allocated on.
pub struct Device {
    /// The `dmabuf_device` it was opened for.
    dev: u64,
    allocator: Box<dyn Allocator>,
}

impl Device {
    pub fn new(dev: u64, allocator: Box<dyn Allocator>) -> Self {
        Device { dev, allocator }
    }

    /// The `dmabuf_device` it was opened for.
    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// What allocates, for the log.
    pub fn describe(&self) -> String {
        self.allocator.describe()
    }

    /// How many planes a buffer of `fourcc` with `modifier` has: one, unless the allocator knows
    /// better.
    pub fn plane_count(&self, fourcc: u32, modifier: u64) -> u32 {
        self.allocator.plane_count(fourcc, modifier).unwrap_or(1)
    }

    /// Allocates a buffer of `fourcc` and `size` with one of `candidates`, down the ladder
    /// ([`allocation_ladder`]). Fails, saying what each attempt answered, when none works.
    pub fn allocate(&self, fourcc: u32, size: (u32, u32), candidates: &[u64]) -> Result<DmabufBuffer, String> {
        let (width, height) = size;
        let mut failures = Vec::new();
        for rung in allocation_ladder(candidates) {
            let allocation = match self
                .allocator
                .allocate(width, height, fourcc, &rung.modifiers, rung.rendering)
            {
                Ok(allocation) => allocation,
                Err(err) => {
                    failures.push(format!("{rung}: {err}"));
                    continue;
                }
            };
            let modifier = match resolve_modifier(allocation.modifier, &rung.modifiers) {
                Ok(modifier) => modifier,
                Err(err) => {
                    failures.push(format!("{rung}: {err}"));
                    continue;
                }
            };
            if allocation.planes.is_empty() {
                failures.push(format!("{rung}: a buffer without planes"));
                continue;
            }
            return Ok(DmabufBuffer {
                dev: self.dev,
                fourcc,
                size,
                modifier,
                planes: allocation.planes,
                _owner: allocation.owner,
            });
        }
        if failures.is_empty() {
            failures.push("no modifier to allocate with".into());
        }
        Err(format!(
            "{} cannot allocate a {width}x{height} {} buffer: {}",
            self.describe(),
            fourcc_name(fourcc),
            failures.join("; ")
        ))
    }
}

/// Devices are the same when they are opened for the same `dmabuf_device`: there is one of each.
impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.dev == other.dev
    }
}

impl Eq for Device {}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field(
                "dev",
                &format_args!("{}:{}", device_major(self.dev), device_minor(self.dev)),
            )
            .field("allocator", &self.describe())
            .finish()
    }
}

/// A dma-buf a capture writes into and a stream hands on.
#[derive(Debug)]
pub struct DmabufBuffer {
    /// The `dmabuf_device` it was allocated for.
    dev: u64,
    fourcc: u32,
    size: (u32, u32),
    modifier: u64,
    planes: Vec<Plane>,
    /// Goes after the planes' fds.
    _owner: Box<dyn Any>,
}

impl DmabufBuffer {
    /// The `dmabuf_device` it was allocated for.
    pub fn dev(&self) -> u64 {
        self.dev
    }

    /// The DRM fourcc of the layout.
    pub fn fourcc(&self) -> u32 {
        self.fourcc
    }

    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The modifier it was allocated with, never INVALID.
    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    pub fn planes(&self) -> &[Plane] {
        &self.planes
    }

    /// Asks Skarn to import the buffer as a `wl_buffer`: the answer, `created` or `failed`, comes
    /// on the params object with `data`.
    pub fn import(&self, linux_dmabuf: &ZwpLinuxDmabufV1, qh: &QueueHandle<MediaState>, data: ImportData) {
        let params = linux_dmabuf.create_params(qh, data);
        let (high, low) = ((self.modifier >> 32) as u32, self.modifier as u32);
        for (index, plane) in self.planes.iter().enumerate() {
            params.add(plane.fd.as_fd(), index as u32, plane.offset, plane.stride, high, low);
        }
        // A buffer's sides fit an i32 (Skarn's constraints are the size of an output or a
        // window).
        params.create(self.size.0 as i32, self.size.1 as i32, self.fourcc, Flags::empty());
    }
}

/// Opens the allocator of a `dmabuf_device`, or says why it cannot.
pub type Opener = Box<dyn Fn(u64) -> Result<Box<dyn Allocator>, String>>;

/// Every device captures asked for, opened once, and which of their layouts allocate.
pub struct Devices {
    open: Opener,
    /// By `dmabuf_device`: `None` for one that could not be opened (said once).
    devices: HashMap<u64, Option<Rc<Device>>>,
    /// Whether a test allocation of `(dmabuf_device, fourcc, modifier)` worked.
    probed: HashMap<(u64, u32, u64), bool>,
    force_shm: bool,
    fail_import: bool,
}

impl fmt::Debug for Devices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Devices")
            .field("devices", &self.devices)
            .field("probed", &self.probed.len())
            .field("force_shm", &self.force_shm)
            .field("fail_import", &self.fail_import)
            .finish_non_exhaustive()
    }
}

impl Devices {
    /// Devices whose allocators `open` opens, with dma-bufs on and imports left alone.
    pub fn new(open: Opener) -> Self {
        Devices {
            open,
            devices: HashMap::new(),
            probed: HashMap::new(),
            force_shm: false,
            fail_import: false,
        }
    }

    /// GBM on render nodes, with [`FORCE_SHM_ENV`] and [`FAIL_IMPORT_ENV`] from the environment.
    pub fn from_env() -> Self {
        let mut devices = Devices::new(Box::new(|dev| open_gbm(dev, Path::new("/sys"))));
        devices.force_shm = crate::env_flag(FORCE_SHM_ENV);
        devices.fail_import = crate::env_flag(FAIL_IMPORT_ENV);
        if devices.force_shm {
            tracing::info!("{FORCE_SHM_ENV} is set: streams offer shm buffers only");
        }
        if devices.fail_import {
            tracing::warn!("{FAIL_IMPORT_ENV} is set: every dma-buf import fails, and streams fall back to shm");
        }
        devices
    }

    /// Opens allocators with `open` from now on, forgetting the devices and layouts known so
    /// far: the tests' stand-in GPU.
    pub fn set_opener(&mut self, open: impl Fn(u64) -> Result<Box<dyn Allocator>, String> + 'static) {
        self.open = Box::new(open);
        self.devices.clear();
        self.probed.clear();
    }

    /// Keeps streams from offering dma-bufs, as [`FORCE_SHM_ENV`] does.
    pub fn set_force_shm(&mut self, force_shm: bool) {
        self.force_shm = force_shm;
    }

    /// Fails every import, as [`FAIL_IMPORT_ENV`] does.
    pub fn set_fail_import(&mut self, fail_import: bool) {
        self.fail_import = fail_import;
    }

    /// Whether every import is to fail.
    pub fn fail_import(&self) -> bool {
        self.fail_import
    }

    /// The device `dev`, opened the first time it is asked for; `None` when dma-bufs are forced
    /// off or it cannot be opened.
    pub fn get(&mut self, dev: u64) -> Option<Rc<Device>> {
        if self.force_shm {
            return None;
        }
        let open = &self.open;
        self.devices
            .entry(dev)
            .or_insert_with(|| {
                let name = format!("{}:{}", device_major(dev), device_minor(dev));
                match open(dev) {
                    Ok(allocator) => {
                        tracing::info!("dma-bufs for dmabuf_device {name} come from {}", allocator.describe());
                        Some(Rc::new(Device::new(dev, allocator)))
                    }
                    Err(err) => {
                        tracing::warn!("no dma-bufs for dmabuf_device {name}, streams use shm: {err}");
                        None
                    }
                }
            })
            .clone()
    }

    /// Those of `modifiers` a buffer of `fourcc` can be allocated with on `device`, in their
    /// order: each proved by a test allocation of [`PROBE_SIZE`] the first time it is asked for.
    pub fn allocatable(&mut self, device: &Device, fourcc: u32, modifiers: &[u64]) -> Vec<u64> {
        let mut probed_now = false;
        let allocatable: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|modifier| *modifier != MOD_INVALID)
            .filter(|modifier| {
                *self.probed.entry((device.dev(), fourcc, *modifier)).or_insert_with(|| {
                    probed_now = true;
                    match device.allocate(fourcc, PROBE_SIZE, &[*modifier]) {
                        Ok(_) => true,
                        Err(err) => {
                            tracing::debug!("{err}");
                            false
                        }
                    }
                })
            })
            .collect();
        if probed_now {
            let modifiers = if allocatable.is_empty() {
                "no modifier Skarn offers".into()
            } else {
                modifier_names(&allocatable)
            };
            tracing::info!(
                "{} allocates {} with {modifiers}",
                device.describe(),
                fourcc_name(fourcc)
            );
        }
        allocatable
    }
}

/// The render node of the `dmabuf_device` `dev`, looked up under the sysfs root `sysfs`.
///
/// The protocol leaves open whether the device is a primary or a render node. A render node
/// (minor 128 and up) is opened as it is; a primary node's render node is the `renderD*` entry
/// among the DRM nodes of the same GPU in sysfs.
pub fn render_node(dev: u64, sysfs: &Path) -> Result<PathBuf, String> {
    let (major, minor) = (device_major(dev), device_minor(dev));
    if minor >= 128 {
        return Ok(PathBuf::from(format!("/dev/dri/renderD{minor}")));
    }
    let dir = sysfs.join(format!("dev/char/{major}:{minor}/device/drm"));
    let entries = std::fs::read_dir(&dir).map_err(|err| {
        format!(
            "{major}:{minor} is not a render node, and {} cannot be read to find one: {err}",
            dir.display()
        )
    })?;
    let names = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
    let name = pick_render_node(names)
        .ok_or_else(|| format!("{major}:{minor} is not a render node, and {} lists none", dir.display()))?;
    Ok(Path::new("/dev/dri").join(name))
}

/// The render node among the entries of a GPU's `drm` directory in sysfs.
fn pick_render_node(names: impl IntoIterator<Item = String>) -> Option<String> {
    names
        .into_iter()
        .filter(|name| {
            name.strip_prefix("renderD")
                .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .min()
}

/// GBM on a render node.
struct Gbm {
    device: gbm::Device<File>,
    path: PathBuf,
}

/// Opens GBM on the render node of `dev` (looked up under `sysfs`).
pub fn open_gbm(dev: u64, sysfs: &Path) -> Result<Box<dyn Allocator>, String> {
    let path = render_node(dev, sysfs)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    let device =
        gbm::Device::new(file).map_err(|err| format!("cannot create a GBM device on {}: {err}", path.display()))?;
    Ok(Box::new(Gbm { device, path }))
}

impl Allocator for Gbm {
    fn describe(&self) -> String {
        format!("GBM ({}) on {}", self.device.backend_name(), self.path.display())
    }

    fn plane_count(&self, fourcc: u32, modifier: u64) -> Option<u32> {
        let format = Fourcc::try_from(fourcc).ok()?;
        self.device
            .format_modifier_plane_count(format, Modifier::from(modifier))
    }

    fn allocate(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
        rendering: bool,
    ) -> io::Result<Allocation> {
        let format = Fourcc::try_from(fourcc)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "GBM does not know the fourcc"))?;
        let usage = if rendering {
            BufferObjectFlags::RENDERING
        } else {
            BufferObjectFlags::empty()
        };
        // Never without a list: the implicit modifier GBM picks then may be none Skarn offered.
        let bo = self.device.create_buffer_object_with_modifiers2::<()>(
            width,
            height,
            format,
            modifiers.iter().map(|modifier| Modifier::from(*modifier)),
            usage,
        )?;
        let planes = (0..bo.plane_count() as i32)
            .map(|plane| {
                let fd = bo
                    .fd_for_plane(plane)
                    .map_err(|_| io::Error::other(format!("GBM exports no fd for plane {plane}")))?;
                Ok(Plane {
                    fd,
                    offset: bo.offset(plane),
                    stride: bo.stride_for_plane(plane),
                })
            })
            .collect::<io::Result<Vec<Plane>>>()?;
        Ok(Allocation {
            modifier: bo.modifier().into(),
            planes,
            owner: Box::new(bo),
        })
    }
}

/// What the answer to an import is about: buffer `slot` of capture `capture`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportData {
    pub capture: CaptureId,
    pub slot: SlotKey,
}

impl Dispatch<ZwpLinuxBufferParamsV1, ImportData> for MediaState {
    fn event(
        state: &mut MediaState,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        data: &ImportData,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        let buffer = match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => Some(buffer),
            zwp_linux_buffer_params_v1::Event::Failed => None,
            _ => return,
        };
        // The params answered, which is all they are for.
        params.destroy();
        state.capture_mut().imported(*data, buffer, Instant::now());
    }

    wayland_client::event_created_child!(MediaState, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

/// Stand-in allocators for the unit tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    /// XRGB8888 as a DRM fourcc.
    pub const XR24: u32 = u32::from_le_bytes(*b"XR24");
    /// XRGB2101010.
    pub const XR30: u32 = u32::from_le_bytes(*b"XR30");
    /// NVIDIA's block-linear modifier for 16-row blocks.
    pub const BLOCK_LINEAR: u64 = 0x0300_0000_0060_6014;

    /// Allocates memfds as NVIDIA's GBM allocates dma-bufs: LINEAR only without usage flags,
    /// block-linear rather than LINEAR from a mixed list, no 10-bit layouts; and, like older
    /// drivers, reports INVALID for a buffer asked for as LINEAR alone. Remembers every attempt.
    #[derive(Clone, Default)]
    pub struct Nvidia {
        pub attempts: Rc<RefCell<Vec<Rung>>>,
    }

    impl Allocator for Nvidia {
        fn describe(&self) -> String {
            "a stand-in NVIDIA".into()
        }

        fn plane_count(&self, _fourcc: u32, _modifier: u64) -> Option<u32> {
            Some(1)
        }

        fn allocate(
            &self,
            width: u32,
            _height: u32,
            fourcc: u32,
            modifiers: &[u64],
            rendering: bool,
        ) -> io::Result<Allocation> {
            self.attempts.borrow_mut().push(Rung::new(modifiers, rendering));
            let einval = || io::Error::from_raw_os_error(22);
            if fourcc == XR30 || (rendering && modifiers.contains(&MOD_LINEAR)) {
                return Err(einval());
            }
            let modifier = if modifiers.contains(&BLOCK_LINEAR) {
                BLOCK_LINEAR
            } else if modifiers == [MOD_LINEAR] {
                MOD_INVALID
            } else {
                return Err(einval());
            };
            let fd = rustix::fs::memfd_create("dmabuf-test", rustix::fs::MemfdFlags::CLOEXEC)?;
            Ok(Allocation {
                modifier,
                planes: vec![Plane {
                    fd,
                    offset: 0,
                    stride: width.next_multiple_of(64) * 4,
                }],
                owner: Box::new(()),
            })
        }
    }

    /// A device of the stand-in NVIDIA, and its attempts.
    pub fn nvidia(dev: u64) -> (Device, Rc<RefCell<Vec<Rung>>>) {
        let allocator = Nvidia::default();
        let attempts = allocator.attempts.clone();
        (Device::new(dev, Box::new(allocator)), attempts)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::testing::{BLOCK_LINEAR, XR24, XR30, nvidia};
    use super::*;

    /// `/dev/dri/renderD128`.
    const RENDER_NODE: u64 = (226 << 8) | 128;
    /// `/dev/dri/card1`.
    const CARD: u64 = (226 << 8) | 1;

    #[test]
    fn the_ladder_keeps_linear_without_flags() {
        assert_eq!(allocation_ladder(&[MOD_LINEAR]), [Rung::new(&[MOD_LINEAR], false)]);
        assert_eq!(
            allocation_ladder(&[BLOCK_LINEAR]),
            [Rung::new(&[BLOCK_LINEAR], true), Rung::new(&[BLOCK_LINEAR], false)]
        );
        assert_eq!(
            allocation_ladder(&[MOD_LINEAR, BLOCK_LINEAR]),
            [
                Rung::new(&[BLOCK_LINEAR], true),
                Rung::new(&[MOD_LINEAR, BLOCK_LINEAR], true),
                Rung::new(&[MOD_LINEAR, BLOCK_LINEAR], false),
                Rung::new(&[MOD_LINEAR], false),
            ]
        );
        assert!(allocation_ladder(&[]).is_empty());
        assert_eq!(
            Rung::new(&[BLOCK_LINEAR, MOD_LINEAR], true).to_string(),
            "[0x0300000000606014, LINEAR] with RENDERING"
        );
        assert_eq!(
            Rung::new(&[MOD_LINEAR], false).to_string(),
            "[LINEAR] without usage flags"
        );
    }

    #[test]
    fn invalid_means_linear_only_for_a_linear_allocation() {
        assert_eq!(resolve_modifier(MOD_INVALID, &[MOD_LINEAR]), Ok(MOD_LINEAR));
        assert_eq!(resolve_modifier(MOD_LINEAR, &[MOD_LINEAR]), Ok(MOD_LINEAR));
        assert_eq!(
            resolve_modifier(BLOCK_LINEAR, &[BLOCK_LINEAR, MOD_LINEAR]),
            Ok(BLOCK_LINEAR)
        );
        assert!(resolve_modifier(MOD_INVALID, &[BLOCK_LINEAR, MOD_LINEAR]).is_err());
        let err = resolve_modifier(0x0300_0000_00e0_8014, &[BLOCK_LINEAR]).unwrap_err();
        assert!(err.contains("0x0300000000e08014"), "{err}");
        assert_eq!(modifier_name(MOD_INVALID), "INVALID");
    }

    /// A mixed list goes down the ladder until the driver takes it; LINEAR alone is allocated
    /// without flags and imported as LINEAR although the driver says INVALID.
    #[test]
    fn allocations_go_down_the_ladder() {
        let (device, attempts) = nvidia(RENDER_NODE);
        let buffer = device.allocate(XR24, (100, 20), &[MOD_LINEAR, BLOCK_LINEAR]).unwrap();
        assert_eq!(buffer.modifier(), BLOCK_LINEAR);
        assert_eq!(
            (buffer.fourcc(), buffer.size(), buffer.dev()),
            (XR24, (100, 20), RENDER_NODE)
        );
        assert_eq!(buffer.planes()[0].stride, 512, "the allocator's stride, not width × 4");
        assert_eq!(*attempts.borrow(), [Rung::new(&[BLOCK_LINEAR], true)]);

        attempts.borrow_mut().clear();
        let buffer = device.allocate(XR24, (64, 32), &[MOD_LINEAR]).unwrap();
        assert_eq!(buffer.modifier(), MOD_LINEAR, "INVALID for LINEAR alone is LINEAR");
        assert_eq!(*attempts.borrow(), [Rung::new(&[MOD_LINEAR], false)]);

        // 10 bits a channel: every attempt fails, and the error says what each answered.
        attempts.borrow_mut().clear();
        let err = device
            .allocate(XR30, (64, 32), &[MOD_LINEAR, BLOCK_LINEAR])
            .unwrap_err();
        assert_eq!(attempts.borrow().len(), 4);
        assert!(err.contains("XR30") && err.contains("a stand-in NVIDIA"), "{err}");
        assert!(err.contains("[LINEAR] without usage flags"), "{err}");
        assert!(device.allocate(XR24, (64, 32), &[]).is_err());
    }

    /// A driver that reports a modifier outside the list for one attempt is asked again.
    #[test]
    fn a_modifier_outside_the_list_is_not_taken() {
        struct Stubborn;
        impl Allocator for Stubborn {
            fn describe(&self) -> String {
                "stubborn".into()
            }
            fn plane_count(&self, _: u32, _: u64) -> Option<u32> {
                None
            }
            fn allocate(&self, _: u32, _: u32, _: u32, modifiers: &[u64], _: bool) -> io::Result<Allocation> {
                let fd = rustix::fs::memfd_create("dmabuf-test", rustix::fs::MemfdFlags::CLOEXEC)?;
                let modifier = if modifiers == [MOD_LINEAR] {
                    MOD_LINEAR
                } else {
                    MOD_INVALID
                };
                Ok(Allocation {
                    modifier,
                    planes: vec![Plane {
                        fd,
                        offset: 0,
                        stride: 256,
                    }],
                    owner: Box::new(()),
                })
            }
        }
        let device = Device::new(RENDER_NODE, Box::new(Stubborn));
        let buffer = device.allocate(XR24, (64, 32), &[BLOCK_LINEAR, MOD_LINEAR]).unwrap();
        assert_eq!(buffer.modifier(), MOD_LINEAR, "the last rung");
        assert!(device.allocate(XR24, (64, 32), &[BLOCK_LINEAR]).is_err());
        assert_eq!(device.plane_count(XR24, BLOCK_LINEAR), 1, "one unless known");
    }

    #[test]
    fn render_nodes_are_found_through_sysfs() {
        let sysfs = tempfile::tempdir().unwrap();
        assert_eq!(
            render_node(RENDER_NODE, sysfs.path()),
            Ok(PathBuf::from("/dev/dri/renderD128"))
        );
        // A primary node: its GPU's render node, from sysfs.
        let drm = sysfs.path().join("dev/char/226:1/device/drm");
        std::fs::create_dir_all(&drm).unwrap();
        let err = render_node(CARD, sysfs.path()).unwrap_err();
        assert!(err.contains("lists none"), "{err}");
        for entry in ["card1", "controlD65", "renderD", "renderD12x", "renderD129"] {
            std::fs::create_dir(drm.join(entry)).unwrap();
        }
        assert_eq!(
            render_node(CARD, sysfs.path()),
            Ok(PathBuf::from("/dev/dri/renderD129"))
        );
        let err = render_node((226 << 8) | 2, sysfs.path()).unwrap_err();
        assert!(err.contains("226:2 is not a render node"), "{err}");
        // Minors past 255 are split across the dev_t.
        let high = (226 << 8) | (1 << 20) | 0x40;
        assert_eq!(
            render_node(high, sysfs.path()),
            Ok(PathBuf::from("/dev/dri/renderD320"))
        );
        assert_eq!(
            pick_render_node(["renderD130".into(), "renderD129".into()]),
            Some("renderD129".into())
        );
    }

    /// Each layout is proved once per device; INVALID is never offered; a device is opened once,
    /// and one that cannot be is not tried again.
    #[test]
    fn the_probe_cache_keeps_what_allocates() {
        let opened = Rc::new(Cell::new(0));
        let attempts = Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut devices = Devices::new(Box::new({
            let opened = opened.clone();
            let attempts = attempts.clone();
            move |dev| {
                opened.set(opened.get() + 1);
                if dev == CARD {
                    return Err("no GPU here".into());
                }
                Ok(Box::new(testing::Nvidia {
                    attempts: attempts.clone(),
                }))
            }
        }));
        let device = devices.get(RENDER_NODE).unwrap();
        assert!(Rc::ptr_eq(&device, &devices.get(RENDER_NODE).unwrap()));
        assert_eq!(opened.get(), 1);
        assert_eq!(
            devices.allocatable(&device, XR24, &[MOD_LINEAR, MOD_INVALID, BLOCK_LINEAR]),
            [MOD_LINEAR, BLOCK_LINEAR]
        );
        assert_eq!(
            devices.allocatable(&device, XR30, &[MOD_LINEAR, BLOCK_LINEAR]),
            [0_u64; 0]
        );
        let probes = attempts.borrow().len();
        assert_eq!(
            devices.allocatable(&device, XR24, &[BLOCK_LINEAR, MOD_LINEAR]),
            [BLOCK_LINEAR, MOD_LINEAR],
            "in the order asked"
        );
        devices.allocatable(&device, XR30, &[MOD_LINEAR]);
        assert_eq!(attempts.borrow().len(), probes, "nothing probed twice");

        assert!(devices.get(CARD).is_none());
        assert!(devices.get(CARD).is_none());
        assert_eq!(opened.get(), 2, "a device that failed is not opened again");

        devices.set_force_shm(true);
        assert!(devices.get(RENDER_NODE).is_none(), "forced off");
        devices.set_force_shm(false);
        assert!(devices.get(RENDER_NODE).is_some());
        assert!(!devices.fail_import());
    }

    /// Allocates what the portal would on this machine's first render node: the ladder with
    /// LINEAR alone, the block-linear list on NVIDIA, and the probe that drops 10-bit layouts
    /// there. It needs a GPU, so it runs only on request:
    /// `cargo test -p xdg-desktop-portal-skarn --lib -- --ignored`.
    #[test]
    #[ignore = "needs a GPU render node"]
    fn gbm_allocates_the_ladder_on_the_render_node() {
        let path = (128..192)
            .map(|minor| PathBuf::from(format!("/dev/dri/renderD{minor}")))
            .find(|path| path.exists())
            .expect("a render node");
        let dev = rustix::fs::stat(&path).unwrap().st_rdev;
        let mut devices = Devices::new(Box::new(|dev| open_gbm(dev, Path::new("/sys"))));
        let device = devices.get(dev).expect("GBM opens the render node");
        println!("{}", device.describe());
        let nvidia = device.describe().starts_with("GBM (nvidia)");

        // LINEAR alone: without usage flags, and reported as LINEAR however the driver says it.
        let buffer = device.allocate(XR24, (64, 32), &[MOD_LINEAR]).unwrap();
        assert_eq!(buffer.modifier(), MOD_LINEAR);
        assert_eq!(buffer.planes().len(), 1);
        assert!(buffer.planes()[0].stride >= 64 * 4);
        assert_eq!(
            devices.allocatable(&device, XR24, &[MOD_INVALID, MOD_LINEAR]),
            [MOD_LINEAR]
        );
        if !nvidia {
            return;
        }

        // Block-linear with LINEAR: block-linear, whose block height follows the buffer's.
        let block_linear: Vec<u64> = (0x10..=0x15).map(|log2| 0x0300_0000_0060_6000 | log2).collect();
        let mixed: Vec<u64> = block_linear.iter().copied().chain([MOD_LINEAR]).collect();
        for (size, expected) in [((64, 32), 0x0300_0000_0060_6012), ((1920, 1080), 0x0300_0000_0060_6014)] {
            let buffer = device.allocate(XR24, size, &mixed).unwrap();
            println!("{size:?}: {}", modifier_name(buffer.modifier()));
            assert_eq!(buffer.modifier(), expected, "{size:?}");
            assert_eq!(buffer.planes().len(), 1);
            assert_eq!(device.plane_count(XR24, buffer.modifier()), 1);
        }
        let allocatable = devices.allocatable(&device, XR24, &mixed);
        assert_eq!(allocatable, mixed, "every block height and LINEAR");
        // No 10-bit dma-bufs on this driver.
        assert_eq!(devices.allocatable(&device, XR30, &mixed), [0_u64; 0]);
        assert!(device.allocate(XR30, (64, 32), &mixed).is_err());
    }
}
