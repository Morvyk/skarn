//! wlr-output-management-unstable-v1 (version 4): kanshi, wlr-randr, wdisplays, nwg-displays
//! and their like list the monitors and arrange them through it.
//!
//! # What clients see
//!
//! A *head* for every connected monitor, whether it is on or not, with its modes and, while it
//! is on, its mode, position, transform, scale and whether variable refresh is allowed
//! ([`HeadState`]). A monitor that is off for power saving is still enabled; one that `enabled =
//! false` or a closed lid ([`crate::lid`]) keeps off is a disabled head. Whenever anything of
//! that changes, every manager is told what did, then `done` with a new serial
//! ([`Skarn::output_management_refresh`], once a loop turn, and only while a client has the
//! manager bound).
//!
//! # What a configuration does
//!
//! `apply` is `configure-output` for several outputs at once ([`Skarn::arrange_outputs`]): the
//! heads it names get a runtime override over `[outputs]`, checked first as a whole and put
//! back as a whole if the driver refuses any of it. Like every override it lasts until the
//! configuration is reloaded or the session ends; nothing is written to the file. `test` only
//! checks.
//!
//! | The client asks                         | What happens                                        |
//! |-----------------------------------------|-----------------------------------------------------|
//! | a serial that is no longer current      | `cancelled`                                         |
//! | to disable the last monitor that is on  | `failed`                                            |
//! | a mode the monitor does not list        | `failed` (Skarn makes up no custom modes)           |
//! | a custom mode that is one of its modes  | that mode                                           |
//! | a scale outside 0.5 to 8                | `failed`                                            |
//! | a scale                                 | the nearest 120th, which is what clients are told   |
//! | adaptive sync as it already is          | nothing: `vrr = "auto"` stays `"auto"`              |
//! | adaptive sync on, off                   | `vrr = "on"`, `"off"`                               |
//! | nothing about a head                    | the head stays as it is                             |
//! | while the settings app tries a layout   | `failed` (its preview owns the arrangement)         |
//!
//! The last but one is more lenient than the protocol's text, which calls a head left out an
//! error; wlroots' compositors do not enforce that either, and a client killed over it would
//! help nobody.
//!
//! # Who sees the manager
//!
//! Regular clients: the user's own unsandboxed tools ([`may_manage_windows`]). Sandboxed
//! clients, the portal's dialogs and XWayland do not.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use skarn_ipc::action::ConfigureOutput;
use smithay::{
    reexports::{
        wayland_protocols_wlr::output_management::v1::server::{
            zwlr_output_configuration_head_v1::{self, ZwlrOutputConfigurationHeadV1},
            zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
            zwlr_output_head_v1::{self, AdaptiveSyncState, ZwlrOutputHeadV1},
            zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
            zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            protocol::wl_output,
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
    utils::Transform,
};
use tracing::{debug, info, warn};

use crate::{
    backend::{apply::output_name, scanner, vrr::VrrMode},
    capture::policy::{client_class, may_manage_windows},
    state::Skarn,
};

const MANAGER_VERSION: u32 = 4;

/// A mode of a head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadMode {
    pub width: i32,
    pub height: i32,
    /// mHz.
    pub refresh: i32,
    pub preferred: bool,
}

/// What a head that is on shows.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadCurrent {
    /// Its mode, as an index into the head's modes; `None` for a mode that is not among them.
    pub mode: Option<usize>,
    /// Where it is in the layout, logical pixels.
    pub position: (i32, i32),
    pub transform: Transform,
    pub scale: f64,
    /// Whether variable refresh is allowed (`vrr` is not `"off"`).
    pub adaptive_sync: bool,
}

/// A connected monitor as the protocol's clients see it.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadState {
    /// The connector's name, which is the `wl_output`'s.
    pub name: String,
    pub description: String,
    pub make: String,
    pub model: String,
    pub serial: String,
    /// Millimetres; `(0, 0)` when unknown.
    pub physical_size: (i32, i32),
    pub modes: Vec<HeadMode>,
    /// `None` while the monitor is not enabled.
    pub current: Option<HeadCurrent>,
}

impl HeadState {
    /// Whether `other` is this head with, at most, another [`HeadState::current`]: its objects
    /// stay, and clients are told what changed. Anything else makes a new head of it.
    fn same_head(&self, other: &HeadState) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.make == other.make
            && self.model == other.model
            && self.serial == other.serial
            && self.physical_size == other.physical_size
            && self.modes == other.modes
    }
}

/// What a configuration asks of a head it enables; `None` leaves a property as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeadPlan {
    pub mode: Option<PlannedMode>,
    pub position: Option<(i32, i32)>,
    pub transform: Option<Transform>,
    pub scale: Option<f64>,
    pub adaptive_sync: Option<bool>,
}

/// The mode a configuration asks for: width, height, refresh in mHz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannedMode {
    /// One of the head's modes (`set_mode`).
    Listed(i32, i32, i32),
    /// Numbers of the client's own (`set_custom_mode`); a refresh of 0 leaves it open.
    Custom(i32, i32, i32),
}

/// The spelling of `transform` in `[outputs]` and `configure-output`.
pub fn transform_name(transform: Transform) -> &'static str {
    match transform {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
    }
}

/// The scale Skarn uses for a `scale` a client sent: the nearest 120th, which is the grain
/// clients are told scales in (wp-fractional-scale). The protocol's fixed-point numbers cannot
/// say 1.2, and an output scaled by what they say instead would be drawn for one scale and
/// shown at another.
pub fn snapped_scale(scale: f64) -> f64 {
    (scale * 120.0).round() / 120.0
}

/// The `configure-output` overrides that do what a configuration asks: `plan` names heads to
/// disable (`None`) or enable, `heads` is what the client was told. Fails for a head that is
/// not there, and for a mode its monitor does not list.
pub fn planned_actions(
    plan: &[(String, Option<HeadPlan>)],
    heads: &[HeadState],
) -> Result<Vec<ConfigureOutput>, String> {
    let mut actions = Vec::new();
    for (name, wanted) in plan {
        let head = heads.iter().find(|head| head.name == *name).ok_or_else(|| format!("no output {name}"))?;
        let mut action = ConfigureOutput {
            output: name.as_str().into(),
            enabled: Some(wanted.is_some()),
            ..ConfigureOutput::default()
        };
        if let Some(wanted) = wanted {
            action.mode = match wanted.mode {
                None => None,
                Some(PlannedMode::Listed(width, height, refresh)) => Some(mode_text(width, height, refresh)),
                Some(PlannedMode::Custom(width, height, refresh)) => {
                    let listed = head.modes.iter().filter(|mode| (mode.width, mode.height) == (width, height));
                    // The monitor's own timings only: a refresh within half a hertz names one.
                    let listed = listed
                        .filter(|mode| refresh == 0 || (mode.refresh - refresh).abs() <= 500)
                        .min_by_key(|mode| ((mode.refresh - refresh).abs(), !mode.preferred));
                    match listed {
                        Some(_) if refresh == 0 => Some(format!("{width}x{height}")),
                        Some(mode) => Some(mode_text(width, height, mode.refresh)),
                        None => {
                            let hz = f64::from(refresh) / 1000.0;
                            return Err(format!("{name} has no mode {width}x{height}@{hz}, and custom modes are not made"));
                        }
                    }
                }
            };
            action.position = wanted.position.map(|(x, y)| [x, y]);
            action.transform = wanted.transform.map(|transform| transform_name(transform).to_owned());
            action.scale = wanted.scale.map(snapped_scale);
            // Only a change: a client that sends back what it was told must not turn
            // `vrr = "auto"` into `"on"`.
            let allowed = head.current.as_ref().map(|current| current.adaptive_sync);
            action.vrr = wanted
                .adaptive_sync
                .filter(|asked| Some(*asked) != allowed)
                .map(|asked| if asked { "on" } else { "off" }.to_owned());
        }
        actions.push(action);
    }
    Ok(actions)
}

/// A mode as `[outputs] mode` spells it, exact to the millihertz.
fn mode_text(width: i32, height: i32, refresh: i32) -> String {
    format!("{width}x{height}@{}.{:03}", refresh / 1000, refresh % 1000)
}

/// What tells a monitor apart from another on the same connector, and what a head is made anew
/// for when it changes.
#[derive(Clone, Debug, PartialEq)]
struct Identity {
    description: String,
    make: String,
    model: String,
    serial: String,
    physical_size: (i32, i32),
}

/// A manager a client has bound, and the objects it was given.
#[derive(Debug)]
struct Bound {
    manager: ZwlrOutputManagerV1,
    heads: Vec<BoundHead>,
}

#[derive(Debug)]
struct BoundHead {
    name: String,
    head: ZwlrOutputHeadV1,
    modes: Vec<ZwlrOutputModeV1>,
}

/// The output-management global, its managers, and what they were last told.
#[derive(Debug)]
pub struct OutputManagementState {
    #[allow(dead_code)] // Kept for the global's lifetime; never removed.
    global: GlobalId,
    /// The serial of the last `done`.
    serial: u32,
    /// What the managers were last told.
    heads: Vec<HeadState>,
    managers: Vec<Bound>,
    /// Who each monitor is, by connector name, with the number of its modes (another number is
    /// another monitor): as its output said while it was on, so that switching it off does not
    /// make another head of it; for a monitor that never was on, from its EDID, which is read
    /// once, as that asks the kernel.
    identities: HashMap<String, (usize, Identity)>,
}

impl OutputManagementState {
    /// Creates `zwlr_output_manager_v1`, visible to the clients [`may_manage_windows`] lets
    /// through.
    pub fn new(dh: &DisplayHandle) -> OutputManagementState {
        OutputManagementState {
            global: dh.create_global::<Skarn, ZwlrOutputManagerV1, ()>(MANAGER_VERSION, ()),
            serial: 0,
            heads: Vec::new(),
            managers: Vec::new(),
            identities: HashMap::new(),
        }
    }

    /// The serial of the last `done`.
    #[cfg(test)]
    pub fn serial(&self) -> u32 {
        self.serial
    }
}

/// User data of a `zwlr_output_head_v1`: the connector's name.
#[derive(Debug)]
pub struct HeadData {
    name: String,
}

/// User data of a `zwlr_output_mode_v1`: its head and its numbers.
#[derive(Debug)]
pub struct ModeData {
    head: String,
    mode: HeadMode,
}

/// User data of a `zwlr_output_configuration_v1`.
#[derive(Debug)]
pub struct ConfigurationData {
    /// The serial it was created with.
    serial: u32,
    plan: Mutex<Plan>,
}

#[derive(Debug, Default)]
struct Plan {
    /// `apply` or `test` was sent.
    used: bool,
    /// The heads named so far: disabled (`None`) or enabled, as their configuration heads say.
    heads: Vec<(String, Option<Arc<Mutex<HeadPlan>>>)>,
}

/// User data of a `zwlr_output_configuration_head_v1`.
#[derive(Debug)]
pub struct ConfigurationHeadData {
    /// The head's name, for `set_mode`.
    head: String,
    plan: Arc<Mutex<HeadPlan>>,
}

/// Sends `state.current` to `bound`: all of it for a head that was off (or is new), else what
/// differs from `before`.
fn send_current(bound: &BoundHead, before: Option<&HeadCurrent>, state: &HeadState) {
    let head = &bound.head;
    let Some(current) = &state.current else {
        if before.is_some() {
            head.enabled(0);
        }
        return;
    };
    if before.is_none() {
        head.enabled(1);
    }
    let changed = |same: fn(&HeadCurrent, &HeadCurrent) -> bool| before.map_or(true, |before| !same(before, current));
    if changed(|a, b| a.mode == b.mode) {
        if let Some(mode) = current.mode.and_then(|index| bound.modes.get(index)) {
            head.current_mode(mode);
        }
    }
    if changed(|a, b| a.position == b.position) {
        head.position(current.position.0, current.position.1);
    }
    if changed(|a, b| a.transform == b.transform) {
        head.transform(wl_output::Transform::from(current.transform));
    }
    if changed(|a, b| a.scale == b.scale) {
        head.scale(current.scale);
    }
    if head.version() >= 4 && changed(|a, b| a.adaptive_sync == b.adaptive_sync) {
        head.adaptive_sync(if current.adaptive_sync {
            AdaptiveSyncState::Enabled
        } else {
            AdaptiveSyncState::Disabled
        });
    }
}

/// Makes the head `state` for the manager of `bound` and tells its client all of it.
fn send_head(dh: &DisplayHandle, bound: &mut Bound, state: &HeadState) {
    let Some(client) = bound.manager.client() else {
        return;
    };
    let version = bound.manager.version();
    let data = HeadData {
        name: state.name.clone(),
    };
    let Ok(head) = client.create_resource::<ZwlrOutputHeadV1, HeadData, Skarn>(dh, version, data) else {
        return;
    };
    bound.manager.head(&head);
    head.name(state.name.clone());
    head.description(state.description.clone());
    if state.physical_size.0 > 0 && state.physical_size.1 > 0 {
        head.physical_size(state.physical_size.0, state.physical_size.1);
    }
    if version >= 2 {
        head.make(state.make.clone());
        head.model(state.model.clone());
        if !state.serial.is_empty() {
            head.serial_number(state.serial.clone());
        }
    }
    let mut modes = Vec::new();
    for mode in &state.modes {
        let data = ModeData {
            head: state.name.clone(),
            mode: *mode,
        };
        let Ok(object) = client.create_resource::<ZwlrOutputModeV1, ModeData, Skarn>(dh, version, data) else {
            continue;
        };
        head.mode(&object);
        object.size(mode.width, mode.height);
        object.refresh(mode.refresh);
        if mode.preferred {
            object.preferred();
        }
        modes.push(object);
    }
    let entry = BoundHead {
        name: state.name.clone(),
        head,
        modes,
    };
    if state.current.is_none() {
        entry.head.enabled(0);
    }
    send_current(&entry, None, state);
    bound.heads.push(entry);
}

impl Skarn {
    /// Every connected monitor as the protocol's clients see it, in connector order.
    pub(crate) fn output_heads(&mut self) -> Vec<HeadState> {
        /// A connector with a monitor on it: its name, its modes, its size in millimetres and
        /// where its EDID is read.
        type Connector<E> = (String, Vec<HeadMode>, (i32, i32), Option<E>);
        let mut connectors: Vec<Connector<_>> = Vec::new();
        if let Some(headless) = &self.backend.headless {
            for spec in &headless.connectors {
                let modes = spec.modes();
                let modes = modes.iter().enumerate().map(|(index, mode)| HeadMode {
                    width: mode.size.w,
                    height: mode.size.h,
                    refresh: mode.refresh,
                    preferred: index == 0,
                });
                connectors.push((spec.name.clone(), modes.collect(), (0, 0), None));
            }
        } else {
            let mut nodes: Vec<_> = self.backend.devices.keys().copied().collect();
            nodes.sort_by_key(|node| node.dev_id());
            for node in nodes {
                for (connector, _) in self.connectors_in_order(node) {
                    let modes = connector.modes().iter().map(|mode| {
                        let preferred = smithay::reexports::drm::control::ModeTypeFlags::PREFERRED;
                        let listed = smithay::output::Mode::from(*mode);
                        HeadMode {
                            width: listed.size.w,
                            height: listed.size.h,
                            refresh: listed.refresh,
                            preferred: mode.mode_type().contains(preferred),
                        }
                    });
                    let (width, height) = connector.size().unwrap_or((0, 0));
                    let size = (width as i32, height as i32);
                    connectors.push((output_name(&connector), modes.collect(), size, Some((node, connector.handle()))));
                }
            }
        }

        let mut heads = Vec::new();
        for (name, modes, size, edid) in connectors {
            // What its output says, while it has one.
            let live = self
                .backend
                .devices
                .values()
                .flat_map(|device| device.surfaces.values())
                .find(|surface| surface.output.name() == name)
                .map(|surface| {
                    let output = &surface.output;
                    let physical = output.physical_properties();
                    let location = output.current_location();
                    let mode = output.current_mode();
                    let current = HeadCurrent {
                        mode: mode.and_then(|mode| {
                            modes.iter().position(|listed| {
                                (listed.width, listed.height, listed.refresh) == (mode.size.w, mode.size.h, mode.refresh)
                            })
                        }),
                        position: (location.x, location.y),
                        transform: output.current_transform(),
                        scale: output.current_scale().fractional_scale(),
                        adaptive_sync: surface.vrr.mode != VrrMode::Off,
                    };
                    let identity = Identity {
                        description: output.description(),
                        make: physical.make,
                        model: physical.model,
                        serial: physical.serial_number,
                        physical_size: if size == (0, 0) { (physical.size.w, physical.size.h) } else { size },
                    };
                    (current, identity)
                });
            let known = self.output_management.identities.get(&name).filter(|(count, _)| *count == modes.len());
            let (current, identity) = match (live, known) {
                (Some((current, identity)), known) => {
                    if known.map(|(_, known)| known) != Some(&identity) {
                        self.output_management.identities.insert(name.clone(), (modes.len(), identity.clone()));
                    }
                    (Some(current), identity)
                }
                (None, Some((_, identity))) => (None, identity.clone()),
                (None, None) => {
                    // As its output will say once it is on (`Skarn::connector_connected`).
                    let read = edid.and_then(|(node, connector)| {
                        let kms = self.backend.devices.get(&node)?.kms.as_ref()?;
                        let blob = scanner::connector_edid(kms.drm_output_manager.device(), connector)?;
                        let edid = scanner::parse_edid(&blob)?;
                        Some((edid.make(), edid.model(), edid.identity().serial))
                    });
                    let (make, model, serial) =
                        read.unwrap_or_else(|| ("Unknown".to_owned(), "Unknown".to_owned(), String::new()));
                    let identity = Identity {
                        description: format!("{make} - {model} - {name}"),
                        make,
                        model,
                        serial,
                        physical_size: size,
                    };
                    self.output_management.identities.insert(name.clone(), (modes.len(), identity.clone()));
                    (None, identity)
                }
            };
            heads.push(HeadState {
                name,
                description: identity.description,
                make: identity.make,
                model: identity.model,
                serial: identity.serial,
                physical_size: identity.physical_size,
                modes,
                current,
            });
        }
        heads
    }

    /// The output-management step of the loop turn: tells the managers what changed about the
    /// monitors since they were last told, then `done` with a new serial. Nothing while no
    /// client has the manager bound, and nothing when nothing changed.
    pub(crate) fn output_management_refresh(&mut self) {
        if self.output_management.managers.is_empty() {
            return;
        }
        let heads = self.output_heads();
        if heads == self.output_management.heads {
            return;
        }
        let dh = self.display_handle.clone();
        let state = &mut self.output_management;
        let before = std::mem::replace(&mut state.heads, heads);
        state.serial = state.serial.wrapping_add(1);
        debug!(serial = state.serial, heads = state.heads.len(), "output management: the outputs changed");
        for bound in &mut state.managers {
            // Heads that went, and heads that are another monitor now.
            bound.heads.retain(|entry| {
                let was = before.iter().find(|head| head.name == entry.name);
                let is = state.heads.iter().find(|head| head.name == entry.name);
                let stays = matches!((was, is), (Some(was), Some(is)) if was.same_head(is));
                if !stays {
                    for mode in &entry.modes {
                        mode.finished();
                    }
                    entry.head.finished();
                }
                stays
            });
            for head in &state.heads {
                match bound.heads.iter().find(|entry| entry.name == head.name) {
                    Some(entry) => {
                        let was = before.iter().find(|was| was.name == head.name);
                        send_current(entry, was.and_then(|was| was.current.as_ref()), head);
                    }
                    None => send_head(&dh, bound, head),
                }
            }
            bound.manager.done(state.serial);
        }
    }

    /// `apply` or `test` of a configuration made with `serial`: what the client is to be told.
    fn output_configuration_result(
        &mut self,
        serial: u32,
        plan: &[(String, Option<HeadPlan>)],
        apply: bool,
    ) -> ConfigurationResult {
        // What the client knows must be what is: the outputs as they are now, told or not yet.
        if serial != self.output_management.serial || self.output_heads() != self.output_management.heads {
            return ConfigurationResult::Cancelled;
        }
        let actions = match planned_actions(plan, &self.output_management.heads) {
            Ok(actions) => actions,
            Err(why) => {
                info!("output management: configuration refused: {why}");
                return ConfigurationResult::Failed;
            }
        };
        match self.arrange_outputs(&actions, apply) {
            Ok(()) => {
                if apply {
                    info!(outputs = actions.len(), "output management: configuration applied");
                }
                ConfigurationResult::Succeeded
            }
            Err(err) => {
                let what = if apply { "applied" } else { "accepted" };
                info!("output management: configuration not {what}: {}", err.message);
                ConfigurationResult::Failed
            }
        }
    }
}

/// How `apply` or `test` went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfigurationResult {
    Succeeded,
    Failed,
    Cancelled,
}

impl GlobalDispatch<ZwlrOutputManagerV1, ()> for Skarn {
    fn bind(
        state: &mut Skarn,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrOutputManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Skarn>,
    ) {
        let manager = init.init(resource, ());
        // The others first, if something changed since they were told: one serial for all.
        state.output_management_refresh();
        let heads = state.output_heads();
        if state.output_management.managers.is_empty() {
            state.output_management.heads = heads;
        }
        let program = client
            .get_data::<crate::client::ClientState>()
            .and_then(|state| state.program.as_deref());
        info!(client = ?client.id(), program, "output manager bound");
        let mut bound = Bound {
            manager,
            heads: Vec::new(),
        };
        let management = &mut state.output_management;
        for head in &management.heads {
            send_head(dh, &mut bound, head);
        }
        bound.manager.done(management.serial);
        management.managers.push(bound);
    }

    fn can_view(client: Client, _data: &()) -> bool {
        may_manage_windows(client_class(&client))
    }
}

impl Dispatch<ZwlrOutputManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        manager: &ZwlrOutputManagerV1,
        request: zwlr_output_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        match request {
            zwlr_output_manager_v1::Request::CreateConfiguration { id, serial } => {
                let data = ConfigurationData {
                    serial,
                    plan: Mutex::new(Plan::default()),
                };
                init.init(id, data);
            }
            zwlr_output_manager_v1::Request::Stop => {
                state.output_management.managers.retain(|bound| bound.manager != *manager);
                manager.finished();
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, manager: &ZwlrOutputManagerV1, _data: &()) {
        state.output_management.managers.retain(|bound| bound.manager != *manager);
    }
}

impl Dispatch<ZwlrOutputHeadV1, HeadData> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        _head: &ZwlrOutputHeadV1,
        _request: zwlr_output_head_v1::Request,
        _data: &HeadData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        // `release`: the object goes in `destroyed`.
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, head: &ZwlrOutputHeadV1, _data: &HeadData) {
        for bound in &mut state.output_management.managers {
            bound.heads.retain(|entry| entry.head != *head);
        }
    }
}

impl Dispatch<ZwlrOutputModeV1, ModeData> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        _mode: &ZwlrOutputModeV1,
        _request: zwlr_output_mode_v1::Request,
        _data: &ModeData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        // `release`: a head keeps its list, and events to a released mode go nowhere.
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ConfigurationData> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        configuration: &ZwlrOutputConfigurationV1,
        request: zwlr_output_configuration_v1::Request,
        data: &ConfigurationData,
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        use zwlr_output_configuration_v1::{Error, Request};
        if matches!(request, Request::Destroy) {
            return;
        }
        let mut plan = data.plan.lock().unwrap();
        if plan.used {
            // `enable_head` made an object: it must exist before the client is told off.
            if let Request::EnableHead { id, head } = request {
                let head = head.data::<HeadData>().map(|data| data.name.clone()).unwrap_or_default();
                init.init(id, ConfigurationHeadData { head, plan: Arc::default() });
            }
            configuration.post_error(Error::AlreadyUsed, "the configuration was applied or tested already");
            return;
        }
        let named = |plan: &Plan, name: &str| plan.heads.iter().any(|(known, _)| known == name);
        match request {
            Request::EnableHead { id, head } => {
                let name = head.data::<HeadData>().map(|data| data.name.clone()).unwrap_or_default();
                let wanted = Arc::new(Mutex::new(HeadPlan::default()));
                let data = ConfigurationHeadData {
                    head: name.clone(),
                    plan: wanted.clone(),
                };
                init.init(id, data);
                if named(&plan, &name) {
                    configuration.post_error(Error::AlreadyConfiguredHead, format!("{name} was configured already"));
                    return;
                }
                plan.heads.push((name, Some(wanted)));
            }
            Request::DisableHead { head } => {
                let name = head.data::<HeadData>().map(|data| data.name.clone()).unwrap_or_default();
                if named(&plan, &name) {
                    configuration.post_error(Error::AlreadyConfiguredHead, format!("{name} was configured already"));
                    return;
                }
                plan.heads.push((name, None));
            }
            request @ (Request::Apply | Request::Test) => {
                plan.used = true;
                let heads: Vec<(String, Option<HeadPlan>)> = plan
                    .heads
                    .iter()
                    .map(|(name, wanted)| (name.clone(), wanted.as_ref().map(|wanted| wanted.lock().unwrap().clone())))
                    .collect();
                drop(plan);
                let apply = matches!(request, Request::Apply);
                match state.output_configuration_result(data.serial, &heads, apply) {
                    ConfigurationResult::Succeeded => configuration.succeeded(),
                    ConfigurationResult::Failed => configuration.failed(),
                    ConfigurationResult::Cancelled => configuration.cancelled(),
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationHeadV1, ConfigurationHeadData> for Skarn {
    fn request(
        _state: &mut Skarn,
        _client: &Client,
        object: &ZwlrOutputConfigurationHeadV1,
        request: zwlr_output_configuration_head_v1::Request,
        data: &ConfigurationHeadData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        use zwlr_output_configuration_head_v1::{Error, Request};
        let mut plan = data.plan.lock().unwrap();
        let twice = |what: &str| object.post_error(Error::AlreadySet, format!("{what} was set already"));
        match request {
            Request::SetMode { mode } => {
                if plan.mode.is_some() {
                    return twice("the mode");
                }
                match mode.data::<ModeData>() {
                    Some(listed) if listed.head == data.head => {
                        let HeadMode { width, height, refresh, .. } = listed.mode;
                        plan.mode = Some(PlannedMode::Listed(width, height, refresh));
                    }
                    _ => object.post_error(Error::InvalidMode, "the mode is not one of the head's"),
                }
            }
            Request::SetCustomMode { width, height, refresh } => {
                if plan.mode.is_some() {
                    return twice("the mode");
                }
                if width <= 0 || height <= 0 || refresh < 0 {
                    object.post_error(Error::InvalidCustomMode, "a mode has a size, and no negative refresh");
                    return;
                }
                plan.mode = Some(PlannedMode::Custom(width, height, refresh));
            }
            Request::SetPosition { x, y } => {
                if plan.position.is_some() {
                    return twice("the position");
                }
                plan.position = Some((x, y));
            }
            Request::SetTransform { transform } => {
                if plan.transform.is_some() {
                    return twice("the transform");
                }
                match transform {
                    WEnum::Value(transform) => plan.transform = Some(Transform::from(transform)),
                    WEnum::Unknown(value) => {
                        object.post_error(Error::InvalidTransform, format!("{value} is no transform"));
                    }
                }
            }
            Request::SetScale { scale } => {
                if plan.scale.is_some() {
                    return twice("the scale");
                }
                if !scale.is_finite() || scale <= 0.0 {
                    object.post_error(Error::InvalidScale, "a scale is above zero");
                    return;
                }
                plan.scale = Some(scale);
            }
            Request::SetAdaptiveSync { state } => {
                if plan.adaptive_sync.is_some() {
                    return twice("adaptive sync");
                }
                match state {
                    WEnum::Value(AdaptiveSyncState::Enabled) => plan.adaptive_sync = Some(true),
                    WEnum::Value(AdaptiveSyncState::Disabled) => plan.adaptive_sync = Some(false),
                    _ => object.post_error(Error::InvalidAdaptiveSyncState, "adaptive sync is enabled or disabled"),
                }
            }
            _ => warn!("output management: a request the protocol does not have"),
        }
    }
}

#[cfg(test)]
mod tests;
