//! wlr-foreign-toplevel-management-unstable-v1: the window list taskbars act on.
//!
//! ext-foreign-toplevel-list ([`crate::capture::toplevels`]) only names windows. Taskbars and
//! docks (Quickshell's `ToplevelManager`, Waybar's taskbar, `lswt`) need more: which window is
//! active, maximized, minimized or fullscreen, which outputs it is on, which window it is a dialog
//! of, and a way to activate, close, maximize, minimize or fullscreen it. Quickshell's hover
//! previews also address hyprland-toplevel-export captures by these handles (01 §7).
//!
//! # What is listed
//!
//! Exactly the windows of the ext list, in its order: the order windows were listed
//! ([`ToplevelInfo::listing_serial`], the IPC's `created_seq`). New handles of one update are
//! announced in that order, so a client can pair a handle with the IPC's window of the same app
//! id and title by rank (01 W27). A window on a hidden workspace is listed and not minimized.
//!
//! A handle's state is what its window's client is told (the latest configure Skarn decided,
//! whether or not the client acked it yet), so a taskbar hears of an activation in the same turn
//! as the window does. `outputs` are the outputs a window in the space overlaps, and its
//! workspace's output for a window of a hidden workspace or a minimized one, as Hyprland reports
//! them: a taskbar that filters by output still shows it.
//!
//! # Updates
//!
//! Event sites only mark the list dirty (through the hooks of [`crate::hooks`]). Once per
//! main-loop turn, after the ext list was synced, [`Skarn::ftm_refresh`] builds a
//! [`ToplevelView`] of every listed window and [`ForeignToplevelManagementState::update`] diffs
//! it against what every manager was told:
//!
//! 1. handles for windows new to a manager are created (`toplevel`), in listing order;
//! 2. every handle is sent what changed (`title`, `app_id`, `output_leave`/`output_enter`,
//!    `state`, `parent`) and one `done`; a new handle gets all of it, `parent` only when it has
//!    one. Because every new handle exists by then, a child names a parent created in the same
//!    update at once;
//! 3. handles of windows no longer listed get `closed` and are inert from then on. Their children
//!    were told `parent(null)` in step 2, before it.
//!
//! A client that binds a `wl_output` later gets `output_enter` for the handles on that output
//! ([`ForeignToplevelManagementState::output_bound`]).
//!
//! # Versions
//!
//! The global has version 3. A handle has its manager's version: the `fullscreen` state goes to
//! v2 and later handles only, and `parent` to v3 handles only.
//!
//! # Requests
//!
//! Every request names the window by the identifier of the ext list's handle its handle was made
//! for, and reaches [`ForeignToplevelManagementHandler::ftm_request`]; requests on an inert
//! handle are ignored. `set_rectangle` with a negative size is the protocol error
//! `invalid_rectangle`; otherwise the rectangle is kept in [`FtmHandleData`] (`0 × 0` forgets it)
//! and nothing uses it yet. For Skarn ([`Skarn::ftm_request`]): `activate` is
//! [`Skarn::activate_window`] (a window of a hidden workspace is shown on the focused output),
//! `set_fullscreen` makes a window fullscreen on its workspace's output whatever output was asked
//! for, because a window never changes workspace behind the user's back.
//!
//! # Who sees it
//!
//! Regular clients only ([`may_manage_windows`]): the protocol acts on every window, which no
//! sandboxed application may, and the portal and its dialogs do not need it.
//!
//! # The compositor's side
//!
//! The dispatch and the diff are generic over the compositor state through
//! [`ForeignToplevelManagementHandler`], so the harness (`src/toplevel_management/tests.rs`)
//! drives them with views it makes up. [`crate::delegate_ftm!`] delegates the protocol's objects.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};

use smithay::{
    desktop::{Window, WindowSurface},
    output::Output,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            backend::{ClientId, ObjectId},
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        },
    },
    utils::{Logical, Rectangle},
};
use tracing::{debug, trace};

use crate::{
    capture::{
        policy::{client_class, may_manage_windows},
        toplevels::{clip, ToplevelId, ToplevelInfo},
    },
    state::Skarn,
    window as win,
    workspace::ActivationSource,
};

#[cfg(test)]
mod tests;

/// Version of the global: the protocol's latest.
const VERSION: u32 = 3;

/// The first handle version with the `fullscreen` state and the fullscreen requests.
const FULLSCREEN_SINCE: u32 = 2;

/// The first handle version with the `parent` event.
const PARENT_SINCE: u32 = 3;

/// What the compositor state provides: the protocol state, and what the requests do.
pub trait ForeignToplevelManagementHandler:
    GlobalDispatch<ZwlrForeignToplevelManagerV1, FtmGlobalData>
    + Dispatch<ZwlrForeignToplevelManagerV1, ()>
    + Dispatch<ZwlrForeignToplevelHandleV1, FtmHandleData>
    + 'static
{
    /// The protocol state.
    fn ftm_state(&mut self) -> &mut ForeignToplevelManagementState;

    /// A client asked for `request` on the listed window `identifier` (through a handle that is
    /// not inert: the window was listed when the request was read).
    fn ftm_request(&mut self, identifier: &ToplevelId, request: FtmRequest);
}

/// What a client asked of a window.
#[derive(Clone, Debug, PartialEq)]
pub enum FtmRequest {
    /// `activate`: focus and raise it.
    Activate,
    /// `close`: ask it to close.
    Close,
    /// `set_maximized` (`true`), `unset_maximized` (`false`).
    SetMaximized(bool),
    /// `set_minimized` (`true`), `unset_minimized` (`false`).
    SetMinimized(bool),
    /// `set_fullscreen` (v2), with the output the client would like.
    SetFullscreen(Option<WlOutput>),
    /// `unset_fullscreen` (v2).
    UnsetFullscreen,
}

/// A listed window as the handles show it: what [`ForeignToplevelManagementState::update`] diffs.
#[derive(Clone, Debug, PartialEq)]
pub struct ToplevelView {
    /// Its identifier in the ext list.
    pub identifier: ToplevelId,
    /// Its place in the listing order ([`ToplevelInfo::listing_serial`]).
    pub listing_serial: u64,
    /// Its title; clipped as the ext list clips it ([`clip`]) before it is sent.
    pub title: String,
    /// Its application id, clipped the same way.
    pub app_id: String,
    pub maximized: bool,
    pub minimized: bool,
    pub activated: bool,
    pub fullscreen: bool,
    /// The names of the outputs it is on (see the [module docs](self)).
    pub outputs: Vec<String>,
    /// The listed window it is a transient child of.
    pub parent: Option<ToplevelId>,
}

impl ToplevelView {
    /// The `state` array of a handle of `version`: the values of the states that hold, each a
    /// `u32` in native byte order, as the protocol says.
    fn states(&self, version: u32) -> Vec<u32> {
        use zwlr_foreign_toplevel_handle_v1::State;
        let mut states = Vec::new();
        for (holds, state) in [
            (self.maximized, State::Maximized),
            (self.minimized, State::Minimized),
            (self.activated, State::Activated),
        ] {
            if holds {
                states.push(state as u32);
            }
        }
        if self.fullscreen && version >= FULLSCREEN_SINCE {
            states.push(State::Fullscreen as u32);
        }
        states
    }
}

/// The global's data: which clients may see it.
pub struct FtmGlobalData {
    filter: Box<dyn Fn(&Client) -> bool + Send + Sync>,
}

/// User data of every handle: which window it is, for requests and for toplevel-export (01 §7).
#[derive(Debug)]
pub struct FtmHandleData {
    /// The ext list's identifier of its window.
    pub identifier: ToplevelId,
    /// `closed` was sent: the handle is inert.
    closed: AtomicBool,
    /// The last `set_rectangle`: a surface of the client and a rectangle relative to it.
    rectangle: Mutex<Option<(WlSurface, Rectangle<i32, Logical>)>>,
}

impl FtmHandleData {
    fn new(identifier: ToplevelId) -> Self {
        FtmHandleData {
            identifier,
            closed: AtomicBool::new(false),
            rectangle: Mutex::new(None),
        }
    }

    /// Whether the handle was told `closed`: its window is not listed any more.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    /// Where the client shows the window (`set_rectangle`), if it said so.
    #[allow(dead_code)] // Nothing uses it in S1 (01 §6.4); the harness reads it.
    pub fn rectangle(&self) -> Option<(WlSurface, Rectangle<i32, Logical>)> {
        self.rectangle.lock().ok().and_then(|rectangle| rectangle.clone())
    }
}

/// What a handle last told its client.
#[derive(Debug, Default)]
struct Sent {
    title: String,
    app_id: String,
    outputs: Vec<WlOutput>,
    states: Vec<u32>,
    parent: Option<ToplevelId>,
}

/// A handle of a manager.
#[derive(Debug)]
struct Handle {
    resource: ZwlrForeignToplevelHandleV1,
    identifier: ToplevelId,
    /// `None` until its first events went out.
    sent: Option<Sent>,
}

impl Handle {
    /// Sends what differs between `view` and what the handle last told, then `done`. `outputs`
    /// are the client's `wl_output`s of the view's outputs; `parent` the handle of this manager
    /// for the view's parent, if it has one.
    fn send(&mut self, view: &ToplevelView, outputs: Vec<WlOutput>, parent: Option<&Handle>) {
        let version = self.resource.version();
        let fresh = self.sent.is_none();
        let sent = self.sent.get_or_insert_with(Sent::default);
        let mut changed = fresh;
        if fresh || sent.title != view.title {
            self.resource.title(view.title.clone());
            sent.title.clone_from(&view.title);
            changed = true;
        }
        if fresh || sent.app_id != view.app_id {
            self.resource.app_id(view.app_id.clone());
            sent.app_id.clone_from(&view.app_id);
            changed = true;
        }
        // A client's `wl_output` that is gone needs no `output_leave` (nor could it get one).
        sent.outputs.retain(|output| output.is_alive());
        for output in &sent.outputs {
            if !outputs.contains(output) {
                self.resource.output_leave(output);
                changed = true;
            }
        }
        for output in &outputs {
            if !sent.outputs.contains(output) {
                self.resource.output_enter(output);
                changed = true;
            }
        }
        sent.outputs = outputs;
        let states = view.states(version);
        if fresh || sent.states != states {
            let bytes: Vec<u8> = states.iter().flat_map(|state| state.to_ne_bytes()).collect();
            self.resource.state(bytes);
            sent.states = states;
            changed = true;
        }
        if version >= PARENT_SINCE {
            let parent_id = parent.map(|parent| parent.identifier.clone());
            if sent.parent != parent_id {
                self.resource.parent(parent.map(|parent| &parent.resource));
                sent.parent = parent_id;
                changed = true;
            }
        }
        if changed {
            self.resource.done();
            trace!(identifier = &*self.identifier, fresh, "wlr toplevel handle updated");
        }
    }

    /// Tells the client the window is gone; the handle is inert from now on.
    fn close(&self) {
        if let Some(data) = self.resource.data::<FtmHandleData>() {
            data.closed.store(true, Ordering::Relaxed);
        }
        if self.resource.is_alive() {
            self.resource.closed();
        }
    }
}

/// A bound manager and its handles.
#[derive(Debug)]
struct Manager {
    resource: ZwlrForeignToplevelManagerV1,
    client: Client,
    /// `stop` was asked (or the object is gone): no new handles, but the existing ones are kept
    /// up to date until they are destroyed.
    stopped: bool,
    /// Its handles, in the order they were created.
    handles: Vec<Handle>,
}

impl Manager {
    fn has(&self, identifier: &ToplevelId) -> bool {
        self.handles.iter().any(|handle| handle.identifier == *identifier)
    }

    fn update<D: ForeignToplevelManagementHandler>(
        &mut self,
        dh: &DisplayHandle,
        views: &[ToplevelView],
        outputs: &dyn Fn(&str, &Client) -> Vec<WlOutput>,
    ) {
        // 1. New handles, in listing order.
        if !self.stopped && self.resource.is_alive() {
            let version = self.resource.version();
            for view in views {
                if self.has(&view.identifier) {
                    continue;
                }
                let data = FtmHandleData::new(view.identifier.clone());
                let Ok(resource) = self
                    .client
                    .create_resource::<ZwlrForeignToplevelHandleV1, _, D>(dh, version, data)
                else {
                    continue;
                };
                self.resource.toplevel(&resource);
                self.handles.push(Handle {
                    resource,
                    identifier: view.identifier.clone(),
                    sent: None,
                });
            }
        }

        // 2. What changed, in listing order.
        for view in views {
            let Some(index) = self
                .handles
                .iter()
                .position(|handle| handle.identifier == view.identifier)
            else {
                continue;
            };
            let client_outputs: Vec<WlOutput> = view
                .outputs
                .iter()
                .flat_map(|name| outputs(name, &self.client))
                .filter(|output| output.is_alive())
                .collect();
            let parent = view
                .parent
                .as_ref()
                .and_then(|parent| self.handles.iter().position(|handle| handle.identifier == *parent))
                .filter(|&parent| parent != index);
            match parent {
                Some(parent) => {
                    let (handle, parent) = two(&mut self.handles, index, parent);
                    handle.send(view, client_outputs, Some(parent));
                }
                None => self.handles[index].send(view, client_outputs, None),
            }
        }

        // 3. Windows no longer listed.
        self.handles.retain(|handle| {
            if views.iter().any(|view| view.identifier == handle.identifier) {
                return true;
            }
            handle.close();
            false
        });
    }
}

/// The elements `index` (mutable) and `other` (shared) of `items`, which differ.
fn two<T>(items: &mut [T], index: usize, other: usize) -> (&mut T, &T) {
    if index < other {
        let (left, right) = items.split_at_mut(other);
        (&mut left[index], &right[0])
    } else {
        let (left, right) = items.split_at_mut(index);
        (&mut right[0], &left[other])
    }
}

/// The global, its managers and what they were told.
pub struct ForeignToplevelManagementState {
    dh: DisplayHandle,
    managers: Vec<Manager>,
    /// The views of the last update, in listing order.
    views: Vec<ToplevelView>,
    /// Something may have changed since the last update.
    dirty: bool,
}

impl std::fmt::Debug for ForeignToplevelManagementState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForeignToplevelManagementState")
            .field("managers", &self.managers)
            .field("views", &self.views)
            .field("dirty", &self.dirty)
            .finish()
    }
}

impl ForeignToplevelManagementState {
    /// Creates the global (version 3), shown to the clients `filter` allows.
    pub fn new<D: ForeignToplevelManagementHandler>(
        dh: &DisplayHandle,
        filter: impl Fn(&Client) -> bool + Send + Sync + 'static,
    ) -> Self {
        let data = FtmGlobalData {
            filter: Box::new(filter),
        };
        dh.create_global::<D, ZwlrForeignToplevelManagerV1, _>(VERSION, data);
        ForeignToplevelManagementState {
            dh: dh.clone(),
            managers: Vec::new(),
            views: Vec::new(),
            dirty: false,
        }
    }

    /// Asks for an update in the next main-loop turn.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether something may have changed since the last update.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// The views of the last update, in listing order.
    pub fn views(&self) -> &[ToplevelView] {
        &self.views
    }

    /// Brings every manager in step with `toplevels` (see the [module docs](self)). `outputs`
    /// gives a client's `wl_output`s of an output by name.
    pub fn update<D: ForeignToplevelManagementHandler>(
        &mut self,
        toplevels: &[ToplevelView],
        outputs: impl Fn(&str, &Client) -> Vec<WlOutput>,
    ) {
        self.dirty = false;
        let mut views: Vec<ToplevelView> = toplevels
            .iter()
            .map(|view| ToplevelView {
                title: clip(view.title.clone()),
                app_id: clip(view.app_id.clone()),
                ..view.clone()
            })
            .collect();
        views.sort_by_key(|view| view.listing_serial);
        for manager in &mut self.managers {
            manager.update::<D>(&self.dh, &views, &outputs);
        }
        self.prune();
        self.views = views;
    }

    /// A client bound `wl_output` of the output `output`: its managers' handles of windows on
    /// that output enter it.
    pub fn output_bound(&mut self, output: &str, wl_output: &WlOutput) {
        let Some(client) = wl_output.client() else {
            return;
        };
        for manager in self
            .managers
            .iter_mut()
            .filter(|manager| manager.client.id() == client.id())
        {
            for handle in &mut manager.handles {
                let Some(sent) = handle.sent.as_mut() else {
                    continue;
                };
                let on_it = self
                    .views
                    .iter()
                    .any(|view| view.identifier == handle.identifier && view.outputs.iter().any(|name| name == output));
                if on_it && !sent.outputs.contains(wl_output) {
                    handle.resource.output_enter(wl_output);
                    handle.resource.done();
                    sent.outputs.push(wl_output.clone());
                }
            }
        }
    }

    /// Forgets the handle `id` (destroyed by its client, or its client went away).
    fn forget_handle(&mut self, id: &ObjectId) {
        for manager in &mut self.managers {
            manager.handles.retain(|handle| handle.resource.id() != *id);
        }
        self.prune();
    }

    /// The manager `id` is gone: it gets no new handles.
    fn manager_gone(&mut self, id: &ObjectId) {
        for manager in &mut self.managers {
            if manager.resource.id() == *id {
                manager.stopped = true;
            }
        }
        self.prune();
    }

    /// Drops the managers that are stopped and have no handle left.
    fn prune(&mut self) {
        self.managers
            .retain(|manager| !(manager.stopped && manager.handles.is_empty()));
    }

    /// Whether client `id` holds a manager (for the tests).
    #[cfg(test)]
    fn has_manager(&self, id: &ClientId) -> bool {
        self.managers.iter().any(|manager| manager.client.id() == *id)
    }
}

impl<D: ForeignToplevelManagementHandler> GlobalDispatch<ZwlrForeignToplevelManagerV1, FtmGlobalData, D>
    for ForeignToplevelManagementState
{
    fn bind(
        state: &mut D,
        _dh: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _global_data: &FtmGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        let manager = data_init.init(resource, ());
        debug!(version = manager.version(), "wlr foreign toplevel manager bound");
        let ftm = state.ftm_state();
        ftm.managers.push(Manager {
            resource: manager,
            client: client.clone(),
            stopped: false,
            handles: Vec::new(),
        });
        // Its handles are announced with the next update, as new windows are.
        ftm.mark_dirty();
    }

    fn can_view(client: Client, global_data: &FtmGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D: ForeignToplevelManagementHandler> Dispatch<ZwlrForeignToplevelManagerV1, (), D>
    for ForeignToplevelManagementState
{
    fn request(
        state: &mut D,
        _client: &Client,
        manager: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            zwlr_foreign_toplevel_manager_v1::Request::Stop => {
                // `finished` destroys the object; `destroyed` then marks the manager stopped.
                state.ftm_state().manager_gone(&manager.id());
                manager.finished();
            }
            _ => unreachable!("zwlr_foreign_toplevel_manager_v1 has one request"),
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, manager: &ZwlrForeignToplevelManagerV1, _data: &()) {
        state.ftm_state().manager_gone(&manager.id());
    }
}

impl<D: ForeignToplevelManagementHandler> Dispatch<ZwlrForeignToplevelHandleV1, FtmHandleData, D>
    for ForeignToplevelManagementState
{
    fn request(
        state: &mut D,
        _client: &Client,
        handle: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        data: &FtmHandleData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;
        if data.is_closed() {
            return;
        }
        let request = match request {
            Request::SetMaximized => FtmRequest::SetMaximized(true),
            Request::UnsetMaximized => FtmRequest::SetMaximized(false),
            Request::SetMinimized => FtmRequest::SetMinimized(true),
            Request::UnsetMinimized => FtmRequest::SetMinimized(false),
            Request::Activate { .. } => FtmRequest::Activate,
            Request::Close => FtmRequest::Close,
            Request::SetFullscreen { output } => FtmRequest::SetFullscreen(output),
            Request::UnsetFullscreen => FtmRequest::UnsetFullscreen,
            Request::SetRectangle {
                surface,
                x,
                y,
                width,
                height,
            } => {
                if width < 0 || height < 0 {
                    handle.post_error(
                        zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle,
                        format!("set_rectangle with a negative size ({width} × {height})"),
                    );
                    return;
                }
                let rectangle = (width != 0 || height != 0)
                    .then(|| (surface, Rectangle::new((x, y).into(), (width, height).into())));
                if let Ok(mut stored) = data.rectangle.lock() {
                    *stored = rectangle;
                }
                return;
            }
            // `destroy` is handled in `destroyed`, which a disconnect reaches as well.
            _ => return,
        };
        state.ftm_request(&data.identifier, request);
    }

    fn destroyed(state: &mut D, _client: ClientId, handle: &ZwlrForeignToplevelHandleV1, _data: &FtmHandleData) {
        state.ftm_state().forget_handle(&handle.id());
    }
}

/// Delegates the protocol's objects of `$ty` to [`ForeignToplevelManagementState`].
#[macro_export]
macro_rules! delegate_ftm {
    ($ty: ty) => {
        ::smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: $crate::toplevel_management::FtmGlobalData
        ] => $crate::toplevel_management::ForeignToplevelManagementState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1: ()
        ] => $crate::toplevel_management::ForeignToplevelManagementState);
        ::smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            ::smithay::reexports::wayland_protocols_wlr::foreign_toplevel::v1::server::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1: $crate::toplevel_management::FtmHandleData
        ] => $crate::toplevel_management::ForeignToplevelManagementState);
    };
}

/*
 * Skarn
 */

/// The global for Skarn: regular clients only (see the [module docs](self)).
pub fn new_state(dh: &DisplayHandle) -> ForeignToplevelManagementState {
    ForeignToplevelManagementState::new::<Skarn>(dh, |client| may_manage_windows(client_class(client)))
}

/// Maximized, activated and fullscreen as `window`'s client is told them: an xdg toplevel's
/// pending state (the last configure Skarn decided, acked or not), an X11 window's properties.
fn told_states(window: &Window) -> (bool, bool, bool) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => toplevel.with_pending_state(|state| {
            (
                state.states.contains(xdg_toplevel::State::Maximized),
                state.states.contains(xdg_toplevel::State::Activated),
                state.states.contains(xdg_toplevel::State::Fullscreen),
            )
        }),
        WindowSurface::X11(surface) => (surface.is_maximized(), surface.is_activated(), surface.is_fullscreen()),
    }
}

impl ForeignToplevelManagementHandler for Skarn {
    fn ftm_state(&mut self) -> &mut ForeignToplevelManagementState {
        &mut self.ftm
    }

    fn ftm_request(&mut self, identifier: &ToplevelId, request: FtmRequest) {
        let Some(window) = self.capture.toplevel(identifier).map(|info| info.window.clone()) else {
            return;
        };
        debug!(identifier = &**identifier, ?request, "wlr foreign toplevel request");
        match request {
            FtmRequest::Activate => self.activate_window(&window, ActivationSource::Ftm),
            FtmRequest::Close => {
                self.anim_close_requested(&window);
                win::send_close(&window)
            }
            FtmRequest::SetMaximized(true) => self.maximize_window(&window),
            FtmRequest::SetMaximized(false) => self.unmaximize_window(&window),
            FtmRequest::SetMinimized(true) => {
                if self.space.elements().any(|shown| *shown == window) {
                    self.minimize_window(&window);
                }
            }
            FtmRequest::SetMinimized(false) => self.restore_window(&window),
            FtmRequest::SetFullscreen(wl_output) => {
                let wl_output = self.ftm_fullscreen_output(&window, wl_output);
                self.fullscreen_window_request(&window, wl_output);
            }
            FtmRequest::UnsetFullscreen => self.unfullscreen_window(&window),
        }
    }
}

impl Skarn {
    /// The output `set_fullscreen(wl_output)` makes `window` fullscreen on: the one asked for if
    /// it is the output of the window's workspace (or the window has none), else the workspace's
    /// output, so that the request never takes a window to another workspace. `None` lets
    /// [`Skarn::fullscreen_window_request`] pick the window's own output.
    fn ftm_fullscreen_output(&self, window: &Window, wl_output: Option<WlOutput>) -> Option<WlOutput> {
        let requested = wl_output.as_ref().and_then(Output::from_resource);
        let home = self.window_workspace_output(window);
        match (requested, home) {
            (Some(requested), Some(home)) if requested != home => {
                let client = wl_output.as_ref().and_then(Resource::client);
                client.and_then(|client| home.client_outputs(&client).next())
            }
            _ => wl_output,
        }
    }

    /// Every listed window as the handles show it, in listing order.
    pub fn ftm_views(&self) -> Vec<ToplevelView> {
        let toplevels: Vec<ToplevelInfo<'_>> = self.capture.toplevels().collect();
        toplevels
            .iter()
            .map(|info| {
                let window = info.window;
                let outputs = if self.space.elements().any(|shown| shown == window) {
                    self.space.outputs_for_element(window)
                } else {
                    // Minimized, or on a hidden workspace: its workspace's output.
                    self.window_workspace_output(window).into_iter().collect()
                };
                let parent = win::transient_parent_window(window)
                    .and_then(|parent| toplevels.iter().find(|other| *other.window == parent))
                    .map(|parent| parent.identifier.clone());
                let (maximized, activated, fullscreen) = told_states(window);
                ToplevelView {
                    identifier: info.identifier.clone(),
                    listing_serial: info.listing_serial,
                    title: info.title.to_owned(),
                    app_id: info.app_id.to_owned(),
                    maximized,
                    minimized: self.is_minimized(window),
                    activated,
                    fullscreen,
                    outputs: outputs.iter().map(Output::name).collect(),
                    parent,
                }
            })
            .collect()
    }

    /// Brings the handles in step with the windows: once per main-loop turn, after the toplevel
    /// list was synced ([`Skarn::capture_refresh`]). Nothing when nothing changed.
    pub fn ftm_refresh(&mut self) {
        // A window can join or leave the ext list without a hook (a null buffer unmaps it).
        let listed_changed = !self.capture.toplevels().map(|info| info.identifier).eq(self
            .ftm
            .views()
            .iter()
            .map(|view| &view.identifier));
        if !self.ftm.is_dirty() && !listed_changed {
            return;
        }
        let views = self.ftm_views();
        let space = &self.space;
        self.ftm.update::<Skarn>(&views, |name, client| {
            space
                .outputs()
                .filter(|output| output.name() == name)
                .flat_map(|output| output.client_outputs(client).collect::<Vec<_>>())
                .collect()
        });
    }

    /// A client bound `wl_output` of `output` ([`Skarn::on_output_bound`]).
    pub(crate) fn ftm_output_bound(&mut self, output: &Output, wl_output: &WlOutput) {
        self.ftm.output_bound(&output.name(), wl_output);
    }
}

crate::delegate_ftm!(Skarn);
