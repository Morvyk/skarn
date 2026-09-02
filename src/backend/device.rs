//! Per-GPU state: the DRM device, its GBM device and allocator, the Vulkan renderer, the
//! connector scanner and the outputs (one [`SurfaceData`] per CRTC).

use std::{collections::HashMap, path::Path};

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
        renderer::ImportDma,
        session::{libseat, Session},
    },
    output::{Mode as WlMode, Output, PhysicalProperties, Scale},
    reexports::{
        calloop::RegistrationToken,
        drm::control::{connector, crtc, ModeTypeFlags},
        rustix::fs::OFlags,
        wayland_protocols::wp::linux_dmabuf::zv1::server::zwp_linux_dmabuf_feedback_v1::TrancheFlags,
    },
    utils::{DeviceFd, Transform},
    wayland::dmabuf::DmabufFeedbackBuilder,
};
use tracing::{debug, error, info, warn};

use super::{
    render_elements::SkarnRenderElement,
    scanner::{self, DrmScanEvent, DrmScanner},
    surface::{log_swapchain_format, SkarnDrmOutputManager, SurfaceData, SurfaceDmabufFeedback},
};
use crate::{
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
    /// The DRM device, allocator and framebuffer exporter.
    pub drm_output_manager: SkarnDrmOutputManager,
    /// The Vulkan renderer for this GPU.
    pub renderer: VulkanRenderer,
    /// The GBM device (also owned by the allocator/exporter/output manager).
    pub gbm: GbmDevice<DrmDeviceFd>,
    /// Connector hotplug tracking.
    pub scanner: DrmScanner,
    /// Formats clients may use for dma-bufs (explicit modifiers only).
    pub dmabuf_formats: FormatSet,
    /// Token of the DRM event source in the event loop.
    pub registration_token: RegistrationToken,
}

/// Errors while adding a GPU.
#[derive(Debug, thiserror::Error)]
pub enum DeviceAddError {
    #[error("failed to open the device through libseat: {0}")]
    DeviceOpen(libseat::Error),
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
        .add_preference_tranche(scanout_device, Some(TrancheFlags::Scanout), plane_formats)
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
        if node != self.backend.primary_node {
            info!(%node, ?path, "skipping secondary GPU (multi-GPU is not supported yet)");
            return Ok(());
        }

        let fd = self
            .backend
            .session
            .open(
                path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(DeviceAddError::DeviceOpen)?;
        let fd = DrmDeviceFd::new(DeviceFd::from(fd));
        let (drm, notifier) = DrmDevice::new(fd.clone(), true).map_err(DeviceAddError::DrmDevice)?;
        let gbm = GbmDevice::new(fd).map_err(DeviceAddError::GbmDevice)?;
        info!(%node, atomic = drm.is_atomic(), "opened drm device");

        let renderer = VulkanRenderer::new(&node).map_err(DeviceAddError::Renderer)?;
        let render_node = renderer.render_node().unwrap_or(node);
        info!(%node, render_node = %render_node, "Vulkan renderer initialised");

        let registration_token = self
            .handle
            .insert_source(notifier, move |event, metadata, state| match event {
                DrmEvent::VBlank(crtc) => state.frame_finish(node, crtc, metadata),
                DrmEvent::Error(err) => error!(%node, "drm device error: {err}"),
            })
            .map_err(|err| DeviceAddError::EventLoop(err.error))?;

        let allocator = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
        let exporter = GbmFramebufferExporter::new(gbm.clone(), Some(render_node));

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
            .dmabuf_formats()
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

        self.backend.devices.insert(
            node,
            Device {
                node,
                render_node,
                surfaces: HashMap::new(),
                drm_output_manager,
                renderer,
                gbm,
                scanner: DrmScanner::new(),
                dmabuf_formats,
                registration_token,
            },
        );

        self.device_changed(node);
        Ok(())
    }

    /// Rescans the connectors of `node` after a udev change event.
    pub(crate) fn device_changed(&mut self, node: DrmNode) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let scan = match device.scanner.scan_connectors(device.drm_output_manager.device()) {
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
        self.fixup_window_positions();
    }

    /// Tears down every output of `node` and forgets the device.
    pub(crate) fn device_removed(&mut self, node: DrmNode) {
        let crtcs: Vec<(connector::Info, crtc::Handle)> = match self.backend.devices.get(&node) {
            Some(device) => device
                .scanner
                .crtcs()
                .map(|(info, crtc)| (info.clone(), crtc))
                .collect(),
            None => return,
        };
        for (connector, crtc) in crtcs {
            self.connector_disconnected(node, connector, crtc);
        }
        if let Some(device) = self.backend.devices.remove(&node) {
            self.handle.remove(device.registration_token);
            info!(%node, "removed drm device");
        }
        self.fixup_window_positions();
    }

    fn connector_connected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let output_name = format!("{}-{}", connector.interface().as_str(), connector.interface_id());
        info!(?crtc, "setting up connector {output_name}");

        let mode_index = connector
            .modes()
            .iter()
            .position(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .unwrap_or(0);
        let Some(drm_mode) = connector.modes().get(mode_index).copied() else {
            warn!(output = output_name, "connector has no modes");
            return;
        };
        let wl_mode = WlMode::from(drm_mode);

        let (make, model, mut planes) = {
            let drm_device = device.drm_output_manager.device();
            let edid = scanner::connector_edid(drm_device, connector.handle())
                .and_then(|blob| scanner::parse_edid(&blob));
            let (make, model) = edid
                .map(|edid| (edid.make(), edid.model()))
                .unwrap_or_else(|| ("Unknown".to_owned(), "Unknown".to_owned()));
            let planes = match drm_device.planes(&crtc) {
                Ok(planes) => planes,
                Err(err) => {
                    warn!(output = output_name, "failed to query crtc planes: {err}");
                    return;
                }
            };
            (make, model, planes)
        };
        if self.backend.options.no_overlay_planes {
            planes.overlay.clear();
        }
        debug!(
            output = output_name,
            primary = planes.primary.len(),
            cursor = planes.cursor.len(),
            overlay = planes.overlay.len(),
            "planes available to the compositor"
        );

        let (phys_w, phys_h) = connector.size().unwrap_or((0, 0));
        let output = Output::new(
            output_name.clone(),
            PhysicalProperties {
                size: (phys_w as i32, phys_h as i32).into(),
                subpixel: connector.subpixel().into(),
                make,
                model,
            },
        );
        let global = output.create_global::<Skarn>(&self.display_handle);
        // Place the new output right of the existing ones.
        let x = self
            .space
            .outputs()
            .filter_map(|o| self.space.output_geometry(o))
            .fold(0, |acc, geometry| acc.max(geometry.loc.x + geometry.size.w));
        let position = (x, 0).into();
        output.set_preferred(wl_mode);
        output.change_current_state(
            Some(wl_mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some(position),
        );
        self.space.map_output(&output, position);
        output.user_data().insert_if_missing(|| OutputId { node, crtc });

        let drm_output = match device
            .drm_output_manager
            .initialize_output::<VulkanRenderer, SkarnRenderElement>(
                crtc,
                drm_mode,
                &[connector.handle()],
                &output,
                Some(planes),
                &mut device.renderer,
                &DrmOutputRenderElements::default(),
            ) {
            Ok(drm_output) => drm_output,
            Err(err) => {
                warn!(output = output_name, "failed to initialise the drm output: {err}");
                self.space.unmap_output(&output);
                self.display_handle.remove_global::<Skarn>(global);
                return;
            }
        };
        log_swapchain_format(&output_name, &drm_output);

        let dmabuf_feedback = drm_output.with_compositor(|compositor| {
            surface_dmabuf_feedback(device.render_node, &device.dmabuf_formats, compositor.surface())
        });

        let extra_frame_flags = if self.backend.options.primary_scanout_any {
            FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT_ANY
        } else {
            FrameFlags::empty()
        };
        let surface = SurfaceData::new(
            output.clone(),
            self.display_handle.clone(),
            global,
            drm_output,
            dmabuf_feedback,
            self.backend.options.disable_direct_scanout,
            extra_frame_flags,
        );
        device.surfaces.insert(crtc, surface);
        info!(
            output = output_name,
            width = wl_mode.size.w,
            height = wl_mode.size.h,
            refresh_mhz = wl_mode.refresh,
            "output enabled"
        );

        self.schedule_repaint_output(&output);
    }

    fn connector_disconnected(&mut self, node: DrmNode, connector: connector::Info, crtc: crtc::Handle) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let output_name = format!("{}-{}", connector.interface().as_str(), connector.interface_id());
        info!(?crtc, "connector {output_name} disconnected");

        if let Some(mut surface) = device.surfaces.remove(&crtc) {
            let timers = surface.take_timers();
            let output = surface.output.clone();
            drop(surface);
            for token in timers {
                self.handle.remove(token);
            }
            self.space.unmap_output(&output);
        }

        // Other outputs may have fallen back to implicit modifiers to satisfy bandwidth limits.
        if let Err(err) = device
            .drm_output_manager
            .try_to_restore_modifiers::<VulkanRenderer, SkarnRenderElement>(
                &mut device.renderer,
                &DrmOutputRenderElements::default(),
            )
        {
            debug!("failed to restore explicit modifiers: {err}");
        }

        let pointer_location = self.clamp_to_outputs(self.pointer.current_location());
        self.pointer.set_location(pointer_location);
        self.schedule_repaint_all();
    }
}
