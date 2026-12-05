//! Per-GPU state: the Vulkan renderer and the outputs (one [`SurfaceData`] per CRTC) and, on KMS,
//! the DRM device, its GBM device and allocator and the connector scanner ([`KmsDevice`]).
//!
//! Every GPU of the seat that Skarn can render on is opened. One of them, the primary one,
//! composes: every scene is made and drawn with its renderer. The outputs of the others are
//! driven by their own KMS device and drawn into by their own renderer, which shows what the
//! primary one composed ([`super::transfer`]).
//!
//! Connector setup honours the configuration ([`Skarn::output_config`]): disabled outputs are
//! remembered in [`KmsDevice::disabled_outputs`] instead of being initialised, the mode, position,
//! scale and transform come from the config, and the HDR capabilities (EDID, connector
//! properties, FP16 plane and render support) are probed so `hdr = "on" | "auto"` can be applied.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use smithay::{
    backend::{
        allocator::{
            format::FormatSet,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc, Modifier,
        },
        drm::{
            compositor::FrameFlags,
            exporter::gbm::GbmFramebufferExporter,
            output::{DrmOutputManager, DrmOutputRenderElements},
            CreateDrmNodeError, DrmDevice, DrmDeviceFd, DrmError, DrmEvent, DrmNode, DrmSurface,
        },
        session::{libseat, Session},
    },
    desktop::{Space, Window},
    output::{Mode as WlMode, Output, PhysicalProperties, Scale},
    reexports::{
        calloop::RegistrationToken,
        drm::control::{connector, crtc, Device as ControlDevice, ModeTypeFlags},
        rustix::fs::OFlags,
        wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags,
    },
    utils::{DeviceFd, Logical, Point, Transform},
    wayland::dmabuf::DmabufFeedbackBuilder,
};
use tracing::{debug, error, info, warn};

use super::{
    apply::{parse_scale, parse_transform, select_mode},
    hdr::{is_fp16, ColorChangeReason, ConnectorColorProps, OutputColor},
    render_elements::SkarnRenderElement,
    scanner::{self, DrmScanEvent, DrmScanner, EdidInfo, OutputIdentity},
    sink::{OutputSink, RemoteSink},
    surface::{log_swapchain_format, SkarnDrmOutputManager, SurfaceData, SurfaceDmabufFeedback},
};
use crate::{
    config::OutputConfig,
    render::{VulkanError, VulkanRenderer},
    state::Skarn,
};

/// Swapchain formats tried in order; the first one the plane and the renderer share wins.
const SUPPORTED_FORMATS: &[Fourcc] = &[
    Fourcc::Abgr2101010,
    Fourcc::Argb2101010,
    Fourcc::Argb8888,
    Fourcc::Abgr8888,
];
const SUPPORTED_FORMATS_8BIT_ONLY: &[Fourcc] = &[Fourcc::Argb8888, Fourcc::Abgr8888];

/// Identifies the CRTC behind an [`Output`] (stored in the output's user data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputId {
    /// The DRM device (primary node).
    pub node: DrmNode,
    /// The CRTC on that device.
    pub crtc: crtc::Handle,
}

/// Everything the backend keeps per GPU.
pub struct Device {
    /// The primary (KMS) node.
    pub node: DrmNode,
    /// The node used for rendering and buffer imports (the render node when it exists).
    pub render_node: DrmNode,
    /// Outputs by CRTC. Declared first so they drop before the output manager.
    pub surfaces: HashMap<crtc::Handle, SurfaceData>,
    /// The KMS side of the GPU; `None` for the headless backend's render node, which has no
    /// connectors. Declared before the renderer so the output manager drops first, as it did
    /// when its fields were the device's own.
    pub kms: Option<KmsDevice>,
    /// The Vulkan renderer for this GPU.
    pub renderer: VulkanRenderer,
    /// Formats clients may use for dma-bufs (explicit modifiers only).
    pub dmabuf_formats: FormatSet,
}

/// What a GPU driven through KMS has beyond a renderer: the DRM device and its outputs'
/// compositors, GBM, connector tracking and the DRM event source.
pub struct KmsDevice {
    /// The DRM device, allocator and framebuffer exporter.
    pub drm_output_manager: SkarnDrmOutputManager,
    /// The GBM device (also owned by the allocator/exporter/output manager).
    pub gbm: GbmDevice<DrmDeviceFd>,
    /// Connector hotplug tracking.
    pub scanner: DrmScanner,
    /// Token of the DRM event source in the event loop.
    pub registration_token: RegistrationToken,
    /// Connected connectors whose output is disabled by the configuration (`enabled = false`).
    pub disabled_outputs: HashSet<connector::Handle>,
    /// How this GPU's outputs are named.
    pub naming: Naming,
}

/// How the outputs of a GPU are named. Those of the first GPU have the kernel's names (`DP-1`).
/// Every GPU numbers its connectors from one, so another GPU's `DP-1` may be a second `DP-1`: a
/// name a GPU before it has is told apart by the GPU's tag, its driver (`DP-1-nvidia`).
///
/// What is taken is every connector of the GPUs before it, connected or not: the names depend
/// on the GPUs alone and never on what is plugged in, so `[outputs.NAME]` means the same
/// connector every time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Naming {
    taken: HashSet<String>,
    tag: String,
}

impl Naming {
    /// The naming of a GPU with `tag`, after GPUs whose connectors have the names `taken`.
    pub fn new(taken: HashSet<String>, tag: String) -> Naming {
        Naming { taken, tag }
    }

    /// The output name of this GPU's connector with the kernel's name `plain`.
    pub fn name(&self, plain: String) -> String {
        if self.taken.contains(&plain) {
            format!("{plain}-{}", self.tag)
        } else {
            plain
        }
    }

    /// What tells a GPU with the kernel driver `driver` apart, where `used` are the tags of the
    /// GPUs before it: the driver's name in the letters and digits of an output name (`nvidia`
    /// for `nvidia-drm`, `virtiogpu`), with a number from the second GPU of a driver on.
    pub fn tag(driver: &str, used: &[String]) -> String {
        let driver = driver.to_ascii_lowercase();
        let driver = driver.strip_suffix("-drm").unwrap_or(&driver);
        let mut tag: String = driver.chars().filter(char::is_ascii_alphanumeric).collect();
        if tag.is_empty() {
            tag.push_str("gpu");
        }
        if !used.contains(&tag) {
            return tag;
        }
        (2u32..)
            .map(|n| format!("{tag}{n}"))
            .find(|numbered| !used.contains(numbered))
            .expect("a number that is not used")
    }
}

/// Errors while adding a GPU.
#[derive(Debug, thiserror::Error)]
pub enum DeviceAddError {
    #[error("failed to open the device through libseat: {0}")]
    DeviceOpen(libseat::Error),
    #[error("there is no libseat session to open the device with (headless)")]
    NoSession,
    #[error("failed to initialise the drm device: {0}")]
    DrmDevice(DrmError),
    #[error("failed to initialise the gbm device: {0}")]
    GbmDevice(std::io::Error),
    #[error("failed to initialise the Vulkan renderer: {0}")]
    Renderer(VulkanError),
    #[error("failed to register the drm event source: {0}")]
    EventLoop(smithay::reexports::calloop::Error),
    #[error("invalid drm node: {0}")]
    DrmNode(#[from] CreateDrmNodeError),
}

/// Gives a new output its current mode, transform, scale and position, maps it into `space` and
/// records its [`OutputId`] and identity. Shared by every backend, before the output's sink exists
/// (a free function: the caller still holds its device). A mirror (`screen` false) is in no
/// layout: it is not mapped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn map_new_output(
    space: &mut Space<Window>,
    output: &Output,
    mode: WlMode,
    transform: Transform,
    scale: Scale,
    position: Point<i32, Logical>,
    id: OutputId,
    identity: OutputIdentity,
    screen: bool,
) {
    output.change_current_state(Some(mode), Some(transform), Some(scale), Some(position));
    if screen {
        space.map_output(output, position);
    }
    output.user_data().insert_if_missing(|| id);
    output.user_data().insert_if_missing(move || identity);
}

/// Builds the render and scanout dma-buf feedback for one CRTC.
fn surface_dmabuf_feedback(
    render_node: DrmNode,
    render_formats: &FormatSet,
    surface: &DrmSurface,
) -> Option<SurfaceDmabufFeedback> {
    let scanout_device = match surface.device_fd().dev_id() {
        Ok(dev) => dev,
        Err(err) => {
            warn!("cannot determine the scanout device id: {err}");
            return None;
        }
    };
    // Only formats we can also render from go into the scanout tranche so there is always a
    // fallback path when a buffer cannot be put on a plane.
    let plane_formats: FormatSet = surface
        .plane_info()
        .formats
        .iter()
        .copied()
        .chain(surface.planes().overlay.iter().flat_map(|plane| plane.formats.iter().copied()))
        .collect::<FormatSet>()
        .intersection(render_formats)
        .copied()
        .filter(|format| format.modifier != Modifier::Invalid)
        .collect();

    let builder = DmabufFeedbackBuilder::new(render_node.dev_id(), render_formats.iter().copied());
    let render_feedback = match builder.clone().build() {
        Ok(feedback) => feedback,
        Err(err) => {
            warn!("cannot build the render dmabuf feedback: {err}");
            return None;
        }
    };
    let scanout_feedback = match builder
        .add_preference_tranche(scanout_device, TrancheFlags::Scanout, plane_formats, 4u32..=u32::MAX)
        .build()
    {
        Ok(feedback) => feedback,
        Err(err) => {
            warn!("cannot build the scanout dmabuf feedback: {err}");
            return None;
        }
    };
    Some(SurfaceDmabufFeedback {
        render_feedback,
        scanout_feedback,
    })
}

impl Skarn {
    /// Opens the GPU at `path`, creates its renderer and output manager and scans its connectors.
    pub(crate) fn device_added(&mut self, node: DrmNode, path: &Path) -> Result<(), DeviceAddError> {
        // A GPU other than the one Skarn composes on shows what that one composed
        // ([`super::transfer`]). Its renderer first: a device Skarn cannot draw on (no Vulkan
        // driver for it) is left as it was found, never opened and its screens never blanked.
        let remote = self.backend.is_remote(node);
        let own_renderer = match remote {
            true => Some(VulkanRenderer::new(&node).map_err(DeviceAddError::Renderer)?),
            false => None,
        };

        let fd = self
            .backend
            .session
            .as_mut()
            .ok_or(DeviceAddError::NoSession)?
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(DeviceAddError::DeviceOpen)?;
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        let (drm, notifier) = DrmDevice::new(fd.clone(), true).map_err(DeviceAddError::DrmDevice)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::GbmDevice)?;
        info!(%node, atomic = drm.is_atomic(), "opened drm device");

        let renderer = match own_renderer {
            Some(renderer) => renderer,
            None => VulkanRenderer::new(&node).map_err(DeviceAddError::Renderer)?,
        };
        let render_node = renderer.render_node().unwrap_or(node);
        info!(%node, render_node = %render_node, remote, "Vulkan renderer initialised");
        if !remote {
            // Screen captures render on the composing GPU: their sessions offer dma-bufs on its
            // render node, in the layouts the renderer can render into.
            self.capture.set_render_device(render_node, &renderer.render_formats());
        }
        // The names of this GPU's outputs, after those of the GPUs that are here already.
        let naming = match remote {
            false => Naming::default(),
            true => {
                let before: Vec<&KmsDevice> = self.backend.devices.values().filter_map(|device| device.kms.as_ref()).collect();
                let taken: HashSet<String> = before
                    .iter()
                    .flat_map(|kms| {
                        scanner::connector_names(kms.drm_output_manager.device())
                            .into_iter()
                            .map(|plain| kms.naming.name(plain))
                    })
                    .collect();
                let used: Vec<String> = before.iter().map(|kms| kms.naming.tag.clone()).collect();
                let driver = driver_name(&drm);
                let naming = Naming::new(taken, Naming::tag(&driver, &used));
                info!(%node, driver, tag = naming.tag, "a GPU beside the one Skarn composes on: its outputs show what that one composed");
                naming
            }
        };

        let registration_token = self
            .handle
            .insert_source(notifier, move |event, metadata, state| match event {
                DrmEvent::VBlank(crtc) => state.frame_finish(node, crtc, metadata),
                DrmEvent::Error(err) => error!(%node, "drm device error: {err}"),
            })
            .map_err(|err| DeviceAddError::EventLoop(err.error))?;

        let allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
        let exporter = GbmFramebufferExporter::new(gbm.clone(), render_node.into());

        let color_formats = if self.backend.options.disable_10bit {
            SUPPORTED_FORMATS_8BIT_ONLY
        } else {
            SUPPORTED_FORMATS
        };
        // Explicit modifiers only: `Invalid` would let GBM pick an opaque layout KMS cannot describe.
        let renderer_formats: Vec<_> = renderer
            .render_formats()
            .iter()
            .filter(|format| format.modifier != Modifier::Invalid)
            .copied()
            .collect();
        let dmabuf_formats: FormatSet = renderer
            .client_dmabuf_formats()
            .iter()
            .filter(|format| format.modifier != Modifier::Invalid)
            .copied()
            .collect();
        debug!(
            render_formats = renderer_formats.len(),
            dmabuf_formats = dmabuf_formats.iter().count(),
            "renderer format sets"
        );

        let drm_output_manager = DrmOutputManager::new(
            drm,
            allocator,
            exporter,
            Some(gbm.clone()),
            color_formats.iter().copied(),
            renderer_formats,
        );

        // What this GPU can lend: a global for it, on which its headsets are offered. One that
        // was here before (the GPU was unplugged and is back) makes way for it.
        if let Some(leasing) = super::lease::Leasing::new(&self.display_handle, node) {
            self.backend.leasing.insert(node, leasing);
        }

        self.backend.devices.insert(
            node,
            Device {
                node,
                render_node,
                surfaces: HashMap::new(),
                kms: Some(KmsDevice {
                    drm_output_manager,
                    gbm,
                    scanner: DrmScanner::new(),
                    registration_token,
                    disabled_outputs: HashSet::new(),
                    naming,
                }),
                renderer,
                dmabuf_formats,
            },
        );

        self.device_changed(node);
        Ok(())
    }

    /// Rescans the connectors of `node` after a udev change event.
    pub(crate) fn device_changed(&mut self, node: DrmNode) {
        let Some(kms) = self.backend.devices.get_mut(&node).and_then(|device| device.kms.as_mut()) else {
            return;
        };
        let scan = match kms.scanner.scan_connectors(kms.drm_output_manager.device()) {
            Ok(scan) => scan,
            Err(err) => {
                warn!(%node, "failed to scan connectors: {err}");
                return;
            }
        };
        for event in scan {
            match event {
                DrmScanEvent::Connected {
                    connector,
                    crtc: Some(crtc),
                } => self.connector_connected(node, connector, crtc),
                DrmScanEvent::Disconnected {
                    connector,
                    crtc: Some(crtc),
                } => self.connector_disconnected(node, connector, crtc),
                DrmScanEvent::Connected { connector, crtc: None } => {
                    warn!(connector = ?connector.handle(), "no free crtc for connector");
                }
                DrmScanEvent::Disconnected { .. } => {}
            }
        }
        self.ipc.notify(skarn_ipc::event::Event::OutputSettingsChanged {});
        self.fixup_window_positions();
    }

    /// Tears down every output of `node` and forgets the device.
    pub(crate) fn device_removed(&mut self, node: DrmNode) {
        let crtcs: Vec<(connector::Info, crtc::Handle)> = match self.backend.devices.get(&node) {
            Some(device) => device
                .kms
                .iter()
                .flat_map(|kms| kms.scanner.crtcs())
                .map(|(info, crtc)| (info.clone(), crtc))
                .collect(),
            None => return,
        };
        for (connector, crtc) in crtcs {
            self.connector_disconnected(node, connector, crtc);
        }
        if let Some(leasing) = self.backend.leasing.get_mut(&node) {
            leasing.retire();
        }
        if let Some(device) = self.backend.devices.remove(&node) {
            if let Some(kms) = &device.kms {
                self.handle.remove(kms.registration_token);
            }
            info!(%node, "removed drm device");
        }
        self.fixup_window_positions();
    }

    /// Creates the output for a connected connector, honouring the configuration for that
    /// output name (or `"*"`): a disabled output is only remembered, otherwise the configured
    /// mode, position, scale, transform and HDR mode are applied.
    pub(crate) fn connector_connected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let output_name = self.backend.output_name(node, &connector);
        if self.offer_for_lease(node, &connector, crtc, &output_name) {
            return;
        }
        // With the closed lid's say ([`crate::lid`]).
        let config = self.output_config_live(&output_name);
        // A screen of the session, or a mirror of one ([`crate::mirror`]).
        let mirror = self.mirror_source(&output_name);
        // An output of another GPU than the composing one: what its frames cross in, and
        // whether the composing GPU can draw FP16, which an HDR frame is.
        let remote = self.backend.is_remote(node).then(|| {
            let fp16 = self.backend.primary_device().is_some_and(|primary| {
                primary.renderer.offscreen_formats().iter().any(|format| is_fp16(*format))
            });
            (self.backend.composer_gbm(), self.backend.options.gpu_copy, fp16)
        });
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(kms) = device.kms.as_mut() else {
            return;
        };
        if !config.enabled {
            info!(?crtc, "connector {output_name} is disabled by the configuration");
            kms.disabled_outputs.insert(connector.handle());
            return;
        }
        kms.disabled_outputs.remove(&connector.handle());
        info!(?crtc, mirror = ?mirror, "setting up connector {output_name}");

        let Some(drm_mode) = select_mode(connector.modes(), config.mode.as_deref(), &output_name) else {
            warn!(output = output_name, "connector has no modes");
            return;
        };
        let wl_mode = WlMode::from(drm_mode);
        let preferred_mode = connector
            .modes()
            .iter()
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .map(|mode| WlMode::from(*mode))
            .unwrap_or(wl_mode);

        let (make, model, identity, edid_primaries, hdr_capabilities, connector_props, mut planes) = {
            let drm_device = kms.drm_output_manager.device();
            let edid = scanner::connector_edid(drm_device, connector.handle())
                .and_then(|blob| scanner::parse_edid(&blob));
            let (make, model) = edid
                .as_ref()
                .map(|edid| (edid.make(), edid.model()))
                .unwrap_or_else(|| ("Unknown".to_owned(), "Unknown".to_owned()));
            let identity = edid.as_ref().map(EdidInfo::identity).unwrap_or_default();
            let primaries = edid.as_ref().and_then(|edid| edid.primaries);
            let hdr = edid.as_ref().map(|edid| edid.hdr).unwrap_or_default();
            let props = ConnectorColorProps::query(drm_device, connector.handle());
            let planes = match drm_device.planes(&crtc) {
                Ok(planes) => planes,
                Err(err) => {
                    warn!(output = output_name, "failed to query crtc planes: {err}");
                    return;
                }
            };
            (make, model, identity, primaries, hdr, props, planes)
        };
        if self.backend.options.no_overlay_planes {
            planes.overlay.clear();
        } else if !planes.overlay.is_empty() && !self.backend.options.nvidia_overlay_planes && is_nvidia(kms.drm_output_manager.device()) {
            // A flip with a client buffer on an overlay plane now and then never completes on
            // NVIDIA, and a pageflip that times out can take the GPU down with it; KWin keeps
            // overlays off there for the same reason (c8465e96be).
            debug!(output = output_name, "overlay planes are not used on NVIDIA (SKARN_NVIDIA_OVERLAY_PLANES=1 offers them)");
            planes.overlay.clear();
        }
        debug!(
            output = output_name,
            primary = planes.primary.len(),
            cursor = planes.cursor.len(),
            overlay = planes.overlay.len(),
            "planes available to the compositor"
        );
        for (kind, list) in [("primary", &planes.primary), ("overlay", &planes.overlay)] {
            for plane in list {
                debug!(
                    output = output_name,
                    plane = kind,
                    zpos = ?plane.zpos,
                    formats = %describe_plane_formats(&plane.formats),
                    "plane formats (the 10-bit and FP16 ones: format modifiers)"
                );
            }
        }
        let fp16_plane = planes
            .primary
            .iter()
            .any(|plane| plane.formats.iter().any(|format| is_fp16(format.code)));
        let fp16_render = device
            .renderer
            .render_formats()
            .iter()
            .any(|format| is_fp16(format.code) && format.modifier != Modifier::Invalid)
            && remote.as_ref().map_or(true, |(_, _, composer_fp16)| *composer_fp16);

        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = Output::new(
            output_name.clone(),
            PhysicalProperties {
                size: (phys_w as i32, phys_h as i32).into(),
                subpixel: connector.subpixel().into(),
                make,
                model,
                serial_number: identity.serial.clone(),
            },
        );
        // A mirror is no output of the clients'.
        let global = mirror.is_none().then(|| output.create_global::<Skarn>(&self.display_handle));
        // The configured position, else right of the existing outputs.
        let position: Point<i32, Logical> = match config.position {
            Some([x, y]) => (x, y).into(),
            None if mirror.is_some() => (0, 0).into(),
            None => {
                let x = self
                    .space
                    .outputs()
                    .filter_map(|o| self.space.output_geometry(o))
                    .fold(0, |acc, geometry| acc.max(geometry.loc.x + geometry.size.w));
                (x, 0).into()
            }
        };
        let scale = parse_scale(config.scale, &output_name);
        let transform = match config.transform.as_deref() {
            None => Transform::Normal,
            Some(name) => parse_transform(name).unwrap_or_else(|| {
                warn!(output = output_name, transform = name, "unknown transform, using normal");
                Transform::Normal
            }),
        };
        output.set_preferred(preferred_mode);
        let mut known_modes: Vec<WlMode> = Vec::new();
        for mode in connector.modes() {
            let mode = WlMode::from(*mode);
            if !known_modes.contains(&mode) {
                output.add_mode(mode);
                known_modes.push(mode);
            }
        }
        let id = OutputId { node, crtc };
        map_new_output(&mut self.space, &output, wl_mode, transform, scale, position, id, identity, mirror.is_none());

        // The SDR swapchain format is only known after `initialize_output`; a placeholder
        // until then (nothing below reads it).
        let mut color = OutputColor::new(
            &config,
            hdr_capabilities,
            edid_primaries,
            connector_props,
            fp16_plane,
            fp16_render,
            Fourcc::Argb8888,
            self.backend.options.disable_hdr,
        );
        info!(output = output_name, "HDR capabilities: {}", color.describe_capabilities());
        // A previous DRM master (or a previous life of this output: unplugged, disabled) may
        // have left HDR properties on the connector; the check after the first presented frame
        // (`reapply`) would only fix that after one wrongly signalled frame. The connector is
        // detached right now, so putting it in order is a cheap commit. Only an output that
        // stays SDR needs it: one that wants HDR is switched, properties included, right after
        // `initialize_output` and before its first frame.
        color.reapply = color.props.is_some();
        {
            let drm_device = kms.drm_output_manager.device();
            let desired = color.desired_state();
            if let Some(props) = color.props.filter(|_| !desired.is_hdr() && drm_device.is_active()) {
                let device_fd = drm_device.device_fd().clone();
                if !props.matches(&device_fd, connector.handle(), None) {
                    match props.commit(&device_fd, connector.handle(), None) {
                        Ok(_) => info!(output = output_name, "stale HDR connector properties reset to SDR"),
                        Err(err) => warn!(
                            output = output_name,
                            "failed to reset the stale HDR connector properties: {err}; retrying after the first frame"
                        ),
                    }
                }
            }
        }

        // Bound first: the manager's lock must be gone before the error arm touches `self`.
        let initialized = kms
            .drm_output_manager
            .lock()
            .initialize_output::<VulkanRenderer, SkarnRenderElement>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                Some(planes),
                &mut device.renderer,
                &DrmOutputRenderElements::default(),
            );
        let drm_output = match initialized {
            Ok(drm_output) => drm_output,
            Err(err) => {
                warn!(output = output_name, "failed to initialise the drm output: {err}");
                self.space.unmap_output(&output);
                if let Some(global) = global {
                    self.display_handle.remove_global::<Skarn>(global);
                }
                // Its bandwidth fallback may have committed frames on the other outputs.
                self.reclear_powered_off(node);
                return;
            }
        };
        log_swapchain_format(&output_name, &drm_output);
        color.sdr_format = drm_output.format();

        // Nothing of an output of another GPU is scanned out: its clients are told nothing of
        // its planes, and keep the formats of the GPU that composes.
        let dmabuf_feedback = match remote {
            Some(_) => None,
            None => drm_output.with_compositor(|compositor| {
                surface_dmabuf_feedback(device.render_node, &device.dmabuf_formats, compositor.surface())
            }),
        };

        let extra_frame_flags = if self.backend.options.primary_scanout_any {
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        } else {
            FrameFlags::empty()
        };
        let vrr_support = crate::backend::vrr::query_support(&drm_output, connector.handle(), &output_name);
        let vrr = crate::backend::vrr::VrrState::new(config.vrr, vrr_support);
        info!(
            output = output_name,
            vrr = %config.vrr,
            support = vrr.support_str(),
            usable = vrr.usable(),
            "variable refresh rate"
        );
        let tearing = crate::backend::surface::Tearing {
            allowed: config.tearing,
            supported: crate::tearing::supported(&drm_output),
            ..Default::default()
        };
        if tearing.allowed {
            info!(
                output = output_name,
                supported = tearing.supported,
                "tearing is allowed for a fullscreen window that asks for it"
            );
        }
        let direct = OutputSink::Drm(drm_output);
        let (sink, disable_direct_scanout) = match remote {
            Some((gbm, copy, _)) => (OutputSink::Remote(Box::new(RemoteSink::new(direct, output.clone(), gbm, copy))), true),
            None => (direct, self.backend.options.disable_direct_scanout),
        };
        let mut surface = SurfaceData::new(
            output.clone(),
            connector.handle(),
            self.display_handle.clone(),
            global,
            sink,
            dmabuf_feedback,
            disable_direct_scanout,
            extra_frame_flags,
            color,
            vrr,
        );
        surface.tearing = tearing;
        surface.mirror = mirror;
        self.finish_output_setup(OutputId { node, crtc }, surface, &config);
    }

    /// The generic tail of an output's setup, once its sink exists: records the surface, puts
    /// the output in the colour state its configuration wants, redraws every output of the device
    /// and announces the new one. Shared by every backend.
    pub(crate) fn finish_output_setup(&mut self, id: OutputId, surface: SurfaceData, config: &OutputConfig) {
        let OutputId { node, crtc } = id;
        let output = surface.output.clone();
        let mirror = surface.mirror.clone();
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        device.surfaces.insert(crtc, surface);
        let mode = output.current_mode();
        info!(
            output = output.name(),
            width = mode.map(|mode| mode.size.w),
            height = mode.map(|mode| mode.size.h),
            refresh_mhz = mode.map(|mode| mode.refresh),
            scale = output.current_scale().fractional_scale(),
            transform = ?output.current_transform(),
            position = ?output.current_location(),
            hdr = ?config.hdr,
            "output enabled"
        );

        let desired = device
            .surfaces
            .get(&crtc)
            .map(|surface| (surface.color.desired_state(), surface.color.state));
        if let Some((desired, current)) = desired {
            if desired != current {
                self.request_color_state(node, crtc, desired, ColorChangeReason::Hotplug);
            }
        }
        // `initialize_output`'s bandwidth fallback may have re-created the sibling outputs'
        // compositors and rendered empty frames on them: redraw every output of the device, and
        // keep those that are off dark (the fallback's commit re-enabled them).
        self.backend.reset_device_buffers(Some(node));
        self.reclear_powered_off(node);
        self.schedule_repaint_device_outputs(node);
        match mirror {
            // No screen of the session: nothing of it is told of one.
            Some(source) => self.mirror_added(&output, &source),
            None => self.on_output_added(&output),
        }
    }

    /// A display that is no monitor of a desktop (a VR headset) is no output of Skarn's: it is
    /// offered on its GPU's lease global, with the CRTC the scan gave it, for the program that
    /// drives it ([`super::lease`]). Returns whether `connector` is such a display. Where the
    /// GPU has no lease global nothing is made of it at all: a headset is never part of the
    /// desktop.
    fn offer_for_lease(&mut self, node: DrmNode, connector: &connector::Info, crtc: crtc::Handle, name: &str) -> bool {
        let Some(kms) = self.backend.devices.get(&node).and_then(|device| device.kms.as_ref()) else {
            return false;
        };
        let drm_device = kms.drm_output_manager.device();
        if !scanner::connector_non_desktop(drm_device, connector.handle()) {
            return false;
        }
        let description = scanner::connector_edid(drm_device, connector.handle())
            .and_then(|blob| scanner::parse_edid(&blob))
            .map(|edid| format!("{} {}", edid.make(), edid.model()))
            .unwrap_or_else(|| "Unknown".to_owned());
        match self.backend.leasing.get_mut(&node) {
            Some(leasing) => {
                info!(?crtc, display = description, "connector {name} is no desktop monitor: offered for lease");
                leasing.offer(connector.handle(), crtc, name.to_owned(), description);
            }
            None => warn!(display = description, "connector {name} is no desktop monitor and this GPU leases nothing: left alone"),
        }
        true
    }

    /// Tears the output of an unplugged connector down.
    pub(crate) fn connector_disconnected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let output_name = self.backend.output_name(node, &connector);
        info!(?crtc, "connector {output_name} disconnected");
        // A display that was on offer for lease had no output.
        if self
            .backend
            .leasing
            .get_mut(&node)
            .is_some_and(|leasing| leasing.withdraw(connector.handle()))
        {
            return;
        }
        if let Some(kms) = self.backend.devices.get_mut(&node).and_then(|device| device.kms.as_mut()) {
            kms.disabled_outputs.remove(&connector.handle());
        }
        self.remove_output(node, crtc);
        self.after_output_removed(node);
    }

    /// Tears the output of `connector` down because the configuration disabled it; the
    /// connector stays known so `enabled = true` can bring it back through
    /// [`Skarn::connector_connected`].
    pub(crate) fn disable_output(&mut self, node: DrmNode, connector: &connector::Info, crtc: crtc::Handle) {
        let output_name = self.backend.output_name(node, connector);
        info!(?crtc, "output {output_name} disabled by the configuration");
        if let Some(kms) = self.backend.devices.get_mut(&node).and_then(|device| device.kms.as_mut()) {
            kms.disabled_outputs.insert(connector.handle());
        }
        self.remove_output(node, crtc);
        self.after_output_removed(node);
    }

    /// Drops the surface of `crtc` (timers, HDR metadata blob, output mapping and global),
    /// leaving the connector in SDR.
    pub(crate) fn remove_output(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let output = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .map(|surface| (surface.output.clone(), surface.mirror.is_some()));
        match output {
            // A mirror was no screen of the session: nothing of it has one to forget.
            Some((output, true)) => self.mirror_removed(&output),
            Some((output, false)) => self.on_output_removed(&output),
            None => {}
        }
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        // Without KMS there are no connector properties to put back.
        let drm = device.kms.as_ref().map(|kms| {
            let drm_device = kms.drm_output_manager.device();
            (drm_device.is_active(), drm_device.device_fd().clone())
        });
        if let Some(mut surface) = device.surfaces.remove(&crtc) {
            let mut timers = surface.take_timers();
            // An output that is off goes with its frame-callback pacer.
            timers.extend(surface.power.take_pacer());
            let output = surface.output.clone();
            // smithay's surface drop only detaches the CRTC and the planes: Colorspace and
            // HDR_OUTPUT_METADATA would stay on the connector and drive whatever is plugged in
            // next (or this output once re-enabled) with HDR signalling until the check after
            // its first frame. Reset them while the CRTC is still ours.
            if let (Some(props), Some((device_active, device_fd))) = (surface.color.props, &drm) {
                if !device_active {
                    debug!(output = output.name(), "device inactive, leaving the connector colour properties as they are");
                } else if !props.matches(device_fd, surface.connector, None) {
                    match props.commit(device_fd, surface.connector, None) {
                        Ok(_) => info!(output = output.name(), "connector colour properties reset to SDR"),
                        Err(err) => warn!(
                            output = output.name(),
                            "failed to reset the connector colour properties to SDR: {err}"
                        ),
                    }
                }
            }
            if let (Some(blob), Some((_, device_fd))) = (surface.color.blob.take(), &drm) {
                if let Err(err) = device_fd.destroy_property_blob(blob) {
                    debug!(output = output.name(), "failed to destroy the HDR metadata blob: {err}");
                }
            }
            drop(surface);
            for token in timers {
                self.handle.remove(token);
            }
            // The panels and wallpapers of an output that is going away are told to close,
            // so their clients can put them somewhere else instead of waiting for a
            // configure from a surface that no longer has anywhere to be.
            for layer in smithay::desktop::layer_map_for_output(&output).layers() {
                layer.layer_surface().send_close();
            }
            self.space.unmap_output(&output);
        }
    }

    /// Bookkeeping after an output went away: explicit modifiers for the remaining outputs,
    /// the pointer position and a repaint.
    pub(crate) fn after_output_removed(&mut self, node: DrmNode) {
        if let Some(device) = self.backend.devices.get_mut(&node) {
            // Other outputs may have fallen back to implicit modifiers to satisfy bandwidth limits.
            if let Some(kms) = device.kms.as_mut() {
                if let Err(err) = kms
                    .drm_output_manager
                    .lock()
                    .try_to_restore_modifiers::<VulkanRenderer, SkarnRenderElement>(
                        &mut device.renderer,
                        &DrmOutputRenderElements::default(),
                    )
                {
                    debug!("failed to restore explicit modifiers: {err}");
                }
            }
            // Whether it succeeded or not, the attempt rendered frames with an empty element
            // list on the remaining outputs: redraw them completely.
            for surface in device.surfaces.values_mut() {
                surface.sink.reset_buffers();
            }
        }
        // The attempt's commits re-enabled the outputs that are off, too.
        self.reclear_powered_off(node);

        let pointer_location = self.clamp_to_outputs(self.pointer.current_location());
        self.pointer.set_location(pointer_location);
        self.schedule_repaint_all();
    }
}

/// The formats of a plane that matter for HDR, as `FOURCC: modifier modifier ...` (modifiers in
/// decimal, as the other log lines write them), for the log: whether a game's 10-bit buffer has a place on the plane is read from it.
fn describe_plane_formats(formats: &smithay::backend::allocator::format::FormatSet) -> String {
    use smithay::backend::allocator::Fourcc;
    let mut out = Vec::new();
    for code in [
        Fourcc::Xbgr2101010,
        Fourcc::Abgr2101010,
        Fourcc::Xrgb2101010,
        Fourcc::Argb2101010,
        Fourcc::Xbgr16161616f,
        Fourcc::Abgr16161616f,
        Fourcc::Xrgb8888,
        Fourcc::Argb8888,
    ] {
        let mut modifiers: Vec<u64> = formats
            .iter()
            .filter(|format| format.code == code)
            .map(|format| u64::from(format.modifier))
            .collect();
        if modifiers.is_empty() {
            continue;
        }
        modifiers.sort_unstable();
        let list: Vec<String> = modifiers.iter().map(u64::to_string).collect();
        out.push(format!("{code}: {}", list.join(" ")));
    }
    if out.is_empty() {
        "none of them".to_owned()
    } else {
        out.join("; ")
    }
}

/// Whether `device` is driven by NVIDIA's kernel driver (`nvidia-drm`).
pub(super) fn is_nvidia(device: &impl smithay::reexports::drm::Device) -> bool {
    driver_name(device).starts_with("nvidia")
}

/// The name of the kernel driver of `device` (`i915`, `amdgpu`, `nvidia-drm`); empty when it
/// does not say.
pub(super) fn driver_name(device: &impl smithay::reexports::drm::Device) -> String {
    device
        .get_driver()
        .map(|driver| driver.name().to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod plane_format_tests {
    use super::*;
    use smithay::backend::allocator::{format::FormatSet, Format, Fourcc, Modifier};

    #[test]
    fn plane_formats_are_listed_for_the_hdr_ones_only() {
        let formats: FormatSet = [
            Format { code: Fourcc::Xbgr2101010, modifier: Modifier::Linear },
            Format { code: Fourcc::Xbgr2101010, modifier: Modifier::from(0x0300_0000_0060_6014) },
            Format { code: Fourcc::Abgr16161616f, modifier: Modifier::Linear },
            Format { code: Fourcc::Nv12, modifier: Modifier::Linear },
        ]
        .into_iter()
        .collect();
        assert_eq!(
            describe_plane_formats(&formats),
            "XB30: 0 216172782120099860; AB4H: 0"
        );
        assert_eq!(describe_plane_formats(&FormatSet::default()), "none of them");
    }
}
