//! The media thread's Wayland side: the globals it binds, and the output and window objects
//! whose events feed the [`Model`].
//!
//! Everything is bound once at startup (03 §8.1): each output with its xdg-output, the toplevel
//! list, the capture managers, wl_shm, linux-dmabuf, the seat and Skarn's portal and screenshot
//! managers (`skarn_portal.rs`). Outputs come and go with the registry while the portal runs.
//! The seat's pointer is what cursor sessions follow (the Metadata cursor mode): the portal takes
//! it when the first one needs it, and never gets its events, having no surfaces. The other
//! globals belong to Skarn for its whole lifetime: one that is missing at startup shows in the
//! capabilities, which the D-Bus side fixes before it claims its name, so a late one is bound
//! but changes nothing that was announced.

use std::collections::HashMap;
use std::ops::RangeInclusive;

use skarn_protocols::portal::v1::client::skarn_notifier_v1::SkarnNotifierV1;
use skarn_protocols::portal::v1::client::skarn_portal_manager_v1::SkarnPortalManagerV1;
use skarn_protocols::portal::v1::client::skarn_remote_desktop_manager_v1::SkarnRemoteDesktopManagerV1;
use skarn_protocols::portal::v1::client::skarn_screenshot_manager_v1::SkarnScreenshotManagerV1;
use wayland_client::globals::GlobalListContents;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};

use super::MediaState;
use super::model::Model;

/// `wl_output` 4 brings `name`, the connector, by which everything names outputs.
const OUTPUT_VERSION: u32 = 4;

/// xdg-output 3 describes the logical geometry exactly and leaves `done` to `wl_output`.
const XDG_OUTPUT_VERSION: RangeInclusive<u32> = 1..=3;

/// linux-dmabuf 4 announces formats and the device through feedback objects, which the capture
/// engine asks for; older versions flood every bind with format events instead.
const DMABUF_VERSION: RangeInclusive<u32> = 4..=4;

/// The protocols the capture engine needs, all at version 1.
const CAPTURE_VERSION: RangeInclusive<u32> = 1..=1;

/// Any seat hands out its pointer; `wl_pointer.release` needs 3.
const SEAT_VERSION: RangeInclusive<u32> = 1..=7;

/// The globals the media thread binds, and the objects of the outputs and windows.
#[derive(Debug, Default)]
pub struct Wayland {
    pub shm: Option<WlShm>,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    pub output_sources: Option<ExtOutputImageCaptureSourceManagerV1>,
    pub toplevel_sources: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    pub copy_capture: Option<ExtImageCopyCaptureManagerV1>,
    seat: Option<WlSeat>,
    /// The seat has a pointer.
    seat_pointer: bool,
    /// The seat's pointer, once a cursor session needed it, while the seat has one.
    pointer: Option<WlPointer>,
    xdg_outputs: Option<ZxdgOutputManagerV1>,
    toplevel_list: Option<ExtForeignToplevelListV1>,
    outputs: Vec<OutputObjects>,
    /// By protocol id, the key of the window in the model.
    toplevels: HashMap<u32, ExtForeignToplevelHandleV1>,
    /// The registry names of the bound singletons, for the log when one goes away.
    singletons: HashMap<u32, &'static str>,
}

/// One output's objects. The registry name is the output's key in the model.
#[derive(Debug)]
struct OutputObjects {
    global: u32,
    output: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
}

impl Wayland {
    /// Whether the toplevel list is bound: windows are known.
    pub fn lists_toplevels(&self) -> bool {
        self.toplevel_list.is_some()
    }

    /// Whether the seat has a pointer for cursor sessions to follow.
    pub fn has_pointer(&self) -> bool {
        self.seat.is_some() && self.seat_pointer
    }

    /// The `wl_output` of the output with registry name `global`.
    pub fn output(&self, global: u32) -> Option<&WlOutput> {
        self.outputs
            .iter()
            .find(|objects| objects.global == global)
            .map(|objects| &objects.output)
    }

    /// The handle of the window with protocol id `key`.
    pub fn toplevel(&self, key: u32) -> Option<&ExtForeignToplevelHandleV1> {
        self.toplevels.get(&key)
    }

    /// Binds output `global` with its xdg-output and adds it to `model`.
    fn bind_output(
        &mut self,
        model: &mut Model,
        registry: &WlRegistry,
        qh: &QueueHandle<MediaState>,
        global: u32,
        version: u32,
    ) {
        if version < OUTPUT_VERSION {
            tracing::warn!(
                "wl_output {global} is version {version}: without its name (version {OUTPUT_VERSION}) it is never \
                 listed, nor captured"
            );
        }
        let output = registry.bind::<WlOutput, u32, MediaState>(global, version.min(OUTPUT_VERSION), qh, global);
        let xdg_output = self
            .xdg_outputs
            .as_ref()
            .map(|manager| manager.get_xdg_output(&output, qh, global));
        model.add_output(global);
        self.outputs.push(OutputObjects {
            global,
            output,
            xdg_output,
        });
    }

    /// The global `global` went away: an output is forgotten; a singleton only logged, since
    /// Skarn never removes one while it runs.
    fn global_removed(&mut self, model: &mut Model, global: u32) {
        if let Some(index) = self.outputs.iter().position(|objects| objects.global == global) {
            let objects = self.outputs.remove(index);
            if let Some(xdg_output) = objects.xdg_output {
                xdg_output.destroy();
            }
            if objects.output.version() >= 3 {
                objects.output.release();
            }
            match model.remove_output(global) {
                Some(info) if !info.name.is_empty() => tracing::info!(output = info.name, "output removed"),
                _ => tracing::debug!("wl_output {global} removed before it was complete"),
            }
        } else if let Some(interface) = self.singletons.remove(&global) {
            tracing::warn!("Skarn removed its {interface} global");
        }
    }
}

/// Binds `global` into `slot` unless one is bound already or its version is below `versions`.
fn bind_singleton<I>(
    slot: &mut Option<I>,
    singletons: &mut HashMap<u32, &'static str>,
    registry: &WlRegistry,
    qh: &QueueHandle<MediaState>,
    (global, version): (u32, u32),
    versions: RangeInclusive<u32>,
) where
    I: Proxy + 'static,
    MediaState: Dispatch<I, ()>,
{
    let interface = I::interface().name;
    if slot.is_some() {
        tracing::debug!("ignoring a second {interface} global ({global})");
    } else if version < *versions.start() {
        tracing::warn!(
            "{interface} is version {version}, the portal needs {}: not using it",
            versions.start()
        );
    } else {
        *slot = Some(registry.bind::<I, (), MediaState>(global, version.min(*versions.end()), qh, ()));
        singletons.insert(global, interface);
    }
}

/// Binds the global `global` if the media thread uses its interface: at startup for every
/// global, later for each that appears.
pub(super) fn bind_global(
    state: &mut MediaState,
    registry: &WlRegistry,
    qh: &QueueHandle<MediaState>,
    global: u32,
    interface: &str,
    version: u32,
) {
    let wayland = &mut state.wayland;
    // Binds the global into the field of `wayland` that holds its interface.
    macro_rules! bind {
        ($field:ident, $versions:expr) => {
            bind_singleton(
                &mut wayland.$field,
                &mut wayland.singletons,
                registry,
                qh,
                (global, version),
                $versions,
            )
        };
    }
    if interface == WlOutput::interface().name {
        wayland.bind_output(&mut state.model, registry, qh, global, version);
    } else if interface == ZxdgOutputManagerV1::interface().name {
        bind!(xdg_outputs, XDG_OUTPUT_VERSION);
        // Outputs bound before the manager get their xdg-output now.
        if let Some(manager) = &wayland.xdg_outputs {
            for objects in wayland
                .outputs
                .iter_mut()
                .filter(|objects| objects.xdg_output.is_none())
            {
                objects.xdg_output = Some(manager.get_xdg_output(&objects.output, qh, objects.global));
            }
        }
    } else if interface == WlShm::interface().name {
        bind!(shm, 1..=1);
    } else if interface == ZwpLinuxDmabufV1::interface().name {
        bind!(dmabuf, DMABUF_VERSION);
    } else if interface == ExtOutputImageCaptureSourceManagerV1::interface().name {
        bind!(output_sources, CAPTURE_VERSION);
    } else if interface == ExtForeignToplevelImageCaptureSourceManagerV1::interface().name {
        bind!(toplevel_sources, CAPTURE_VERSION);
    } else if interface == ExtImageCopyCaptureManagerV1::interface().name {
        bind!(copy_capture, CAPTURE_VERSION);
    } else if interface == ExtForeignToplevelListV1::interface().name {
        bind!(toplevel_list, CAPTURE_VERSION);
    } else if interface == WlSeat::interface().name {
        bind!(seat, SEAT_VERSION);
    } else if interface == SkarnPortalManagerV1::interface().name && state.portal.bind(registry, qh, global, version) {
        wayland
            .singletons
            .insert(global, SkarnPortalManagerV1::interface().name);
    } else if interface == SkarnScreenshotManagerV1::interface().name
        && state.portal.bind_screenshots(registry, qh, global, version)
    {
        wayland
            .singletons
            .insert(global, SkarnScreenshotManagerV1::interface().name);
    } else if interface == SkarnNotifierV1::interface().name
        && state.portal.bind_notifier(registry, qh, global, version)
    {
        wayland.singletons.insert(global, SkarnNotifierV1::interface().name);
    } else if interface == SkarnRemoteDesktopManagerV1::interface().name
        && state.portal.bind_remote(registry, qh, global, version)
    {
        wayland
            .singletons
            .insert(global, SkarnRemoteDesktopManagerV1::interface().name);
    }
}

/// Globals that appear or go while the portal runs: outputs above all. Those present at
/// startup are bound from the global list instead.
impl Dispatch<WlRegistry, GlobalListContents> for MediaState {
    fn event(
        state: &mut MediaState,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        qh: &QueueHandle<MediaState>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => bind_global(state, registry, qh, name, &interface, version),
            wl_registry::Event::GlobalRemove { name } => state.wayland.global_removed(&mut state.model, name),
            _ => {}
        }
    }
}

/// The user data is the output's registry name, its key in the model.
impl Dispatch<WlOutput, u32> for MediaState {
    fn event(
        state: &mut MediaState,
        _output: &WlOutput,
        event: wl_output::Event,
        global: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        if let wl_output::Event::Done = event {
            output_done(&mut state.model, *global);
            return;
        }
        let Some(info) = state.model.output_pending(*global) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                transform: WEnum::Value(transform),
                ..
            } => info.transform = transform,
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                info.mode = (width, height);
                info.refresh_mhz = refresh;
            }
            wl_output::Event::Scale { factor } => info.scale = factor,
            wl_output::Event::Name { name } => info.name = name,
            wl_output::Event::Description { description } => info.description = description,
            _ => {}
        }
    }
}

/// Publishes output `global`'s pending properties, and logs the output when that lists it.
fn output_done(model: &mut Model, global: u32) {
    if let Some(info) = model.output_done(global) {
        tracing::info!(
            output = info.name,
            "output {}: {}x{} logical at {},{}",
            info.description,
            info.logical_size.0,
            info.logical_size.1,
            info.position.0,
            info.position.1
        );
    }
}

/// The user data is the output's registry name.
impl Dispatch<ZxdgOutputV1, u32> for MediaState {
    fn event(
        state: &mut MediaState,
        _xdg_output: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        if let zxdg_output_v1::Event::Done = event {
            // Only before version 3; since then wl_output.done covers these events too.
            output_done(&mut state.model, *global);
            return;
        }
        let Some(info) = state.model.output_pending(*global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => info.position = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => info.logical_size = (width, height),
            // wl_output's own name wins; this one only helps a wl_output below version 4.
            zxdg_output_v1::Event::Name { name } if info.name.is_empty() => info.name = name,
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                let key = toplevel.id().protocol_id();
                state.model.add_toplevel(key);
                state.wayland.toplevels.insert(key, toplevel);
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                tracing::warn!("Skarn stopped listing windows");
                list.destroy();
                state.wayland.toplevel_list = None;
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(MediaState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

/// A handle's key in the model is its protocol id.
impl Dispatch<ExtForeignToplevelHandleV1, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        let key = handle.id().protocol_id();
        match event {
            ext_foreign_toplevel_handle_v1::Event::Done => state.model.toplevel_done(key),
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.wayland.toplevels.remove(&key);
                handle.destroy();
                if let Some(info) = state.model.remove_toplevel(key) {
                    tracing::debug!(window = info.identifier, app_id = info.app_id, "window closed");
                }
            }
            event => {
                let Some(info) = state.model.toplevel_pending(key) else {
                    return;
                };
                match event {
                    ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => info.identifier = identifier,
                    ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => info.app_id = app_id,
                    ext_foreign_toplevel_handle_v1::Event::Title { title } => info.title = title,
                    _ => {}
                }
            }
        }
    }
}

impl MediaState {
    /// The seat's pointer, which cursor sessions follow: taken when the first one needs it.
    /// `None` without a seat that has a pointer.
    pub(crate) fn seat_pointer(&mut self) -> Option<WlPointer> {
        let wayland = &mut self.wayland;
        let seat = wayland.seat.as_ref().filter(|_| wayland.seat_pointer)?;
        let pointer = wayland
            .pointer
            .get_or_insert_with(|| seat.get_pointer(self.capture.queue_handle(), ()));
        Some(pointer.clone())
    }
}

/// The seat says whether it has a pointer; the portal's is released when it no longer has.
impl Dispatch<WlSeat, ()> for MediaState {
    fn event(
        state: &mut MediaState,
        _seat: &WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<MediaState>,
    ) {
        let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        else {
            return;
        };
        let wayland = &mut state.wayland;
        wayland.seat_pointer = capabilities.contains(wl_seat::Capability::Pointer);
        if wayland.seat_pointer {
            return;
        }
        if let Some(pointer) = wayland.pointer.take() {
            tracing::info!("the seat has no pointer any more");
            if pointer.version() >= 3 {
                pointer.release();
            }
        }
    }
}

// The portal has no surfaces: its pointer never enters one, and brings no events.
wayland_client::delegate_noop!(MediaState: ignore WlPointer);

// The formats wl_shm announces come again in every capture session's constraints, and
// linux-dmabuf 4 sends no events on the manager itself.
wayland_client::delegate_noop!(MediaState: ignore WlShm);
wayland_client::delegate_noop!(MediaState: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_noop!(MediaState: ZxdgOutputManagerV1);
wayland_client::delegate_noop!(MediaState: ExtOutputImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(MediaState: ExtForeignToplevelImageCaptureSourceManagerV1);
wayland_client::delegate_noop!(MediaState: ExtImageCopyCaptureManagerV1);
