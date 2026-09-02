# smithay 0.7.0 API map 05 — Wayland frontend state/handlers, input (seat/keyboard/pointer), desktop (Space/Window)

All paths are relative to the checked-out `smithay-0.7` tree (`Cargo.toml` says `version = "0.7.0"`). Line numbers refer to that tree. Dependency versions pinned by smithay 0.7 (`Cargo.toml:32-67`): `calloop = "0.14.0"`, `wayland-server = "0.31.9"`, `wayland-protocols = "0.32.8"`, `wayland-backend = "0.3.10"`, `xkbcommon = "0.8.0"` (which re-exports `xkeysym::Keysym` / `xkeysym::KeyCode as Keycode`), `cursor-icon = "1.2.0"`, `input = "0.9.0"` (libinput).

Everything below was copied from the source; nothing is from memory of other versions.

---

## 0. Minimal reference: what smallvil (the 160-line compositor) implements

smallvil (`smallvil/src/*.rs`) is the canonical minimum. It implements exactly these handler traits and delegates:

| Trait | delegate macro | file |
|---|---|---|
| `CompositorHandler` + `BufferHandler` + `ShmHandler` | `delegate_compositor!(Smallvil); delegate_shm!(Smallvil);` | `smallvil/src/handlers/compositor.rs:20-61` |
| `SeatHandler` | `delegate_seat!(Smallvil);` | `smallvil/src/handlers/mod.rs:20-38` |
| `SelectionHandler` + `DataDeviceHandler` + `ClientDndGrabHandler` + `ServerDndGrabHandler` | `delegate_data_device!(Smallvil);` | `smallvil/src/handlers/mod.rs:44-57` |
| `OutputHandler` (empty impl) | `delegate_output!(Smallvil);` | `smallvil/src/handlers/mod.rs:63-64` |
| `XdgShellHandler` | `delegate_xdg_shell!(Smallvil);` | `smallvil/src/handlers/xdg_shell.rs:30-127` |

State constructors used (`smallvil/src/state.rs:112-130`):
```rust
let compositor_state = CompositorState::new::<Self>(&dh);
let xdg_shell_state = XdgShellState::new::<Self>(&dh);
let shm_state = ShmState::new::<Self>(&dh, vec![]);
let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
let mut seat_state = SeatState::new();
let data_device_state = DataDeviceState::new::<Self>(&dh);
let popups = PopupManager::default();
let mut seat: Seat<Self> = seat_state.new_wl_seat(&dh, "winit");
seat.add_keyboard(Default::default(), 200, 25).unwrap();   // XkbConfig::default(), repeat_delay=200ms, repeat_rate=25
seat.add_pointer();
let space = Space::default();
```

---

## 1. Event loop / Display integration (calloop 0.14 + wayland-server 0.31)

### 1.1 wayland-server API used
- `Display::<State>::new() -> Result<Display<State>, InitError>` (wayland-server `display.rs:43`)
- `Display::handle(&self) -> DisplayHandle` (`display.rs:50`)
- `Display::dispatch_clients(&mut self, state: &mut State) -> std::io::Result<usize>` (`display.rs:58`)
- `Display::flush_clients(&mut self) -> std::io::Result<()>` (`display.rs:63`); `DisplayHandle::flush_clients(&mut self)` also exists (`display.rs:205`)
- `impl<State> AsFd for Display<State>` (`display.rs:73`) — so it can be wrapped in `calloop::generic::Generic`.
- `DisplayHandle::insert_client(&mut self, stream: UnixStream, data: Arc<dyn ClientData>) -> std::io::Result<Client>` (`display.rs:105-112`)
- `DisplayHandle::get_client(&self, id: ObjectId) -> Result<Client, InvalidId>` (`display.rs:115`)
- `DisplayHandle::create_global<State, I: Resource + 'static, U: Send + Sync + 'static>(&self, version: u32, data: U) -> GlobalId where State: GlobalDispatch<I, U> + 'static` (`display.rs:126`)
- `Client::get_data<Data: ClientData + 'static>(&self) -> Option<&Data>` (wayland-server `client.rs:31`)

### 1.2 `ClientData` (wayland-backend 0.3.17 `src/server_api.rs:110-122`)
```rust
pub trait ClientData: downcast_rs::DowncastSync {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
    fn debug(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { ... }  // default
}
// DisconnectReason (wayland-backend types/server.rs:58): ConnectionClosed | ProtocolError(ProtocolError)
```
smallvil's client state (`smallvil/src/state.rs:213-221`) — this is REQUIRED because `CompositorHandler::client_compositor_state` must return a `&CompositorClientState` per client:
```rust
#[derive(Default)]
pub struct ClientState { pub compositor_state: CompositorClientState }
impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}
```

### 1.3 `ListeningSocketSource` (`src/wayland/socket.rs:58-135`)
- `pub fn new_auto() -> Result<ListeningSocketSource, BindError>` (`:65`) — binds `wayland-1..wayland-32` (skips wayland-0).
- `pub fn with_name(name: &str) -> Result<ListeningSocketSource, BindError>` (`:80`)
- `pub fn socket_name(&self) -> &OsStr` (`:90`)
- `impl EventSource for ListeningSocketSource { type Event = UnixStream; type Metadata = (); type Ret = (); type Error = io::Error; }` (`:95-103`)

### 1.4 calloop 0.14.4 pieces
- `EventLoop::<'l, Data>::try_new() -> calloop::Result<Self>` (`loop_logic.rs:408`), `handle(&self) -> LoopHandle<'l, Data>` (`:434`), `get_signal(&self) -> LoopSignal` (`:641`), `dispatch<D: Into<Option<Duration>>>(&mut self, timeout: D, data: &mut Data) -> calloop::Result<()>` (`:627`), `run<F, D: Into<Option<Duration>>>(&mut self, timeout: D, data: &mut Data, cb: F) -> calloop::Result<()> where F: FnMut(&mut Data)` (`:657`).
- `LoopSignal::stop(&self)` (`:838`), `LoopSignal::wakeup(&self)` (`:848`).
- `LoopHandle::insert_source<S, F>(&self, source: S, callback: F) -> Result<RegistrationToken, InsertError<S>> where S: EventSource + 'l, F: FnMut(S::Event, &mut S::Metadata, &mut Data) -> S::Ret + 'l` (`loop_logic.rs:101-108`).
- `Generic::new(file: F, interest: Interest, mode: Mode) -> Generic<F, std::io::Error>` (`sources/generic.rs:189`); `impl<F: AsFd, E> EventSource for Generic<F, E> { type Event = Readiness; type Metadata = NoIoDrop<F>; type Ret = Result<PostAction, E>; }` (`:271-273`); `NoIoDrop::get_mut` is `pub unsafe fn get_mut(&mut self) -> &mut T` (`:122`).

### 1.5 Exact integration code (smallvil `state.rs:162-202`)
```rust
fn init_wayland_listener(display: Display<Smallvil>, event_loop: &mut EventLoop<CalloopData>) -> OsString {
    let listening_socket = ListeningSocketSource::new_auto().unwrap();
    let socket_name = listening_socket.socket_name().to_os_string();
    let loop_handle = event_loop.handle();
    loop_handle
        .insert_source(listening_socket, move |client_stream, _, state| {
            state.display_handle
                .insert_client(client_stream, Arc::new(ClientState::default()))
                .unwrap();
        })
        .expect("Failed to init the wayland event source.");
    loop_handle
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state| {
                // Safety: we don't drop the display
                unsafe { display.get_mut().dispatch_clients(&mut state.state).unwrap(); }
                Ok(PostAction::Continue)
            },
        )
        .unwrap();
    socket_name
}
```
anvil does the same but with `Data = AnvilState` directly (no wrapper struct) and stores `handle: LoopHandle<'static, AnvilState<BackendData>>` and `display_handle: DisplayHandle` in the state (`anvil/src/state.rs:129-133`, `520-549`). After each frame, call `display_handle.flush_clients()` (smallvil `winit.rs:104`).

Exit: `loop_signal.stop()` (smallvil `winit.rs:110`) or anvil's `running: Arc<AtomicBool>` + `store(false)` (`input_handler.rs:69-72`) checked by its run loop.

---

## 2. `wayland::compositor` (`src/wayland/compositor/mod.rs`)

### 2.1 `CompositorHandler` (`:557-603`)
```rust
pub trait CompositorHandler {
    fn compositor_state(&mut self) -> &mut CompositorState;                              // required
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState; // required
    fn new_surface(&mut self, surface: &WlSurface) { }                                    // default no-op
    fn new_subsurface(&mut self, surface: &WlSurface, parent: &WlSurface) { }             // default no-op
    fn commit(&mut self, surface: &WlSurface);                                            // required
    fn destroyed(&mut self, _surface: &WlSurface) {}                                      // default no-op
}
```
### 2.2 State types
- `CompositorState::new<D>(display: &DisplayHandle) -> Self where D: GlobalDispatch<WlCompositor, ()> + GlobalDispatch<WlSubcompositor, ()> + 'static` (`:680`) — wl_compositor v5; `new_v6` (`:694`) for v6.
- `CompositorClientState` (`:615`, `impl Default :620`): `blocker_cleared<D: CompositorHandler + 'static>(&self, state: &mut D, dh: &DisplayHandle)` (`:633`), `set_client_scale(&self, f64)` (`:655`), `client_scale(&self) -> f64` (`:663`).
- `SurfaceData { pub role: Option<&'static str>, pub data_map: UserDataMap, pub cached_state: MultiCache }` (`:165-174`).
- `SurfaceAttributes` (`:191-251`): `buffer: Option<BufferAssignment>`, `buffer_delta: Option<Point<i32, Logical>>`, `buffer_scale: i32`, `buffer_transform: wl_output::Transform`, `opaque_region: Option<RegionAttributes>`, `input_region: Option<RegionAttributes>`, `damage: Vec<Damage>`, `frame_callbacks: Vec<wl_callback::WlCallback>`.
- `enum BufferAssignment { Removed, NewBuffer(wl_buffer::WlBuffer) }` (`:178-183`).
- `enum Damage { Surface(Rectangle<i32, Logical>), Buffer(Rectangle<i32, Buffer>) }` (`:140-147`).
- `RegionAttributes { rects: Vec<(RectangleKind, Rectangle<i32, Logical>)> }`, `contains(point)` (`:287-307`).
### 2.3 Free functions
- `with_states<F, T>(surface: &WlSurface, f: F) -> T where F: FnOnce(&SurfaceData) -> T` (`:399`)
- `get_parent(surface: &WlSurface) -> Option<WlSurface>` (`:372`), `get_children` (`:377`)
- `is_sync_subsurface(surface: &WlSurface) -> bool` (`:382`)
- `get_role(surface) -> Option<&'static str>` (`:387`), `give_role` (`:394`)
- `with_surface_tree_upward/downward<F1,F2,F3,T>(surface, initial: T, filter, processor, post_filter)` with `F1: FnMut(&WlSurface,&SurfaceData,&T)->TraversalAction<T>, F2: FnMut(&WlSurface,&SurfaceData,&T), F3: FnMut(...)->bool` (`:335-367`)
- `send_surface_state(surface, data, scale: i32, transform: Transform)` (`:409`) — sends preferred_buffer_scale/transform (wl_surface v6).
- `add_pre_commit_hook<D, F>(surface, hook: F) -> HookId where F: Fn(&mut D, &DisplayHandle, &WlSurface) + Send + Sync + 'static, D: 'static` (`:452`) — asserts `D` equals the `D` used in `CompositorState::new<D>`. `add_post_commit_hook` (`:480`), `add_destruction_hook<D,F>(surface, F: Fn(&mut D, &WlSurface) + ...)` (`:507`), `remove_*_hook(surface, HookId)` (`:529-541`).
- `add_blocker(surface: &WlSurface, blocker: impl Blocker + Send + 'static)` (`:552`).
- `pub trait Blocker { fn state(&self) -> BlockerState; }` (`transaction.rs:54-57`); `enum BlockerState { Pending, Released, Cancelled }` (`transaction.rs:61-67`). When a blocker is released you must call `client_compositor_state(&client).blocker_cleared(self, &dh)` (see anvil `shell/mod.rs:146-166` where a `dmabuf.generate_blocker(Interest::READ)` source or `acquire_point.generate_blocker()` (`drm_syncobj/sync_point.rs:176`) source is inserted into the loop and its callback calls `blocker_cleared`).
### 2.4 `delegate_compositor!` (`:728-757`)
`delegate_compositor!(State);` or generic `delegate_compositor!(@<BackendData: Backend + 'static> AnvilState<BackendData>);` — dispatches WlCompositor(()), WlSubcompositor(()), WlSurface(SurfaceUserData), WlRegion(RegionUserData), WlCallback(()), WlSubsurface(SubsurfaceUserData).

### 2.5 Reference `commit` impl (smallvil `handlers/compositor.rs:29-47`)
```rust
fn commit(&mut self, surface: &WlSurface) {
    on_commit_buffer_handler::<Self>(surface);   // smithay::backend::renderer::utils, src/backend/renderer/utils/wayland.rs:369 `pub fn on_commit_buffer_handler<D: 'static>(surface: &WlSurface)`
    if !is_sync_subsurface(surface) {
        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) { root = parent; }
        if let Some(window) = self.space.elements().find(|w| w.toplevel().unwrap().wl_surface() == &root) {
            window.on_commit();
        }
    };
    xdg_shell::handle_commit(&mut self.popups, &self.space, surface);
    resize_grab::handle_commit(&mut self.space, surface);
}
```
anvil additionally (`shell/mod.rs:117-171`) uses `new_surface` to add a pre-commit hook that, when the pending buffer is a dmabuf, installs a `DmabufBlocker`/`DrmSyncPointBlocker` so the commit is deferred until the buffer fence / acquire point signals.

---

## 3. `wayland::buffer::BufferHandler` (`src/wayland/buffer/mod.rs:18-23`)
```rust
pub trait BufferHandler {
    fn buffer_destroyed(&mut self, buffer: &wl_buffer::WlBuffer);   // required
}
```
No delegate macro (it is a supertrait of `ShmState::new`'s `D` bound and of `DmabufHandler`).

---

## 4. `wayland::shm` (`src/wayland/shm/mod.rs`)
- `ShmState::new<D>(display: &DisplayHandle, formats: impl IntoIterator<Item = wl_shm::Format>) -> ShmState where D: GlobalDispatch<WlShm, ()> + Dispatch<WlShm, ()> + Dispatch<WlShmPool, ShmPoolUserData> + BufferHandler + ShmHandler + 'static` (`:142-160`). Argb8888/Xrgb8888 are always added (`:154-155`). wl_shm version 2.
- `ShmState::update_formats(&mut self, formats)` (`:175`), `global(&self) -> GlobalId` (`:163`).
- `pub trait ShmHandler { fn shm_state(&self) -> &ShmState; }` (`:184-187`).
- `with_buffer_contents<F,T>(buffer, f: F) -> Result<T, BufferAccessError> where F: FnOnce(*const u8, usize, BufferData) -> T` (`:241`); `with_buffer_contents_mut` (`:279`); `BufferData { offset, width, height, stride: i32, format: wl_shm::Format }` (`:454-465`); `shm_format_to_fourcc` / `fourcc_to_shm_format` const fns (`:318-335`).
- `delegate_shm!(State);` (`:504-520`) — WlShm(()), WlShmPool(ShmPoolUserData), WlBuffer(ShmBufferUserData).

---

## 5. `wayland::shell::xdg` (`src/wayland/shell/xdg/mod.rs`)

### 5.1 `XdgShellHandler` (`:1090-1213`) — every method in 0.7
```rust
#[allow(unused_variables)]
pub trait XdgShellHandler {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState;                                   // REQUIRED
    fn new_client(&mut self, client: ShellClient) {}
    fn client_pong(&mut self, client: ShellClient) {}
    fn new_toplevel(&mut self, surface: ToplevelSurface);                                  // REQUIRED
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState);            // REQUIRED
    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {}
    fn resize_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial, edges: xdg_toplevel::ResizeEdge) {}
    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial);       // REQUIRED
    fn maximize_request(&mut self, surface: ToplevelSurface) { surface.send_configure(); }
    fn unmaximize_request(&mut self, surface: ToplevelSurface) {}
    fn fullscreen_request(&mut self, surface: ToplevelSurface, output: Option<wl_output::WlOutput>) { surface.send_configure(); }
    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {}
    fn minimize_request(&mut self, surface: ToplevelSurface) {}
    fn show_window_menu(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial, location: Point<i32, Logical>) {}
    fn ack_configure(&mut self, surface: wl_surface::WlSurface, configure: Configure) {}
    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32); // REQUIRED
    fn client_destroyed(&mut self, client: ShellClient) {}
    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {}
    fn popup_destroyed(&mut self, surface: PopupSurface) {}
    fn app_id_changed(&mut self, surface: ToplevelSurface) {}
    fn title_changed(&mut self, surface: ToplevelSurface) {}
    fn parent_changed(&mut self, surface: ToplevelSurface) {}
}
```
Required: `xdg_shell_state`, `new_toplevel`, `new_popup`, `grab`, `reposition_request`.

### 5.2 `XdgShellState` (`:1220-1301`)
- `new<D>(display: &DisplayHandle) -> XdgShellState where D: GlobalDispatch<XdgWmBase, ()> + 'static` (`:1229`) — xdg_wm_base v6, default WmCapabilities Fullscreen/Maximize/Minimize/WindowMenu.
- `new_with_capabilities<D>(display, capabilities: impl Into<WmCapabilitySet>)` (`:1245`), `replace_capabilities` (`:1267`).
- `toplevel_surfaces(&self) -> &[ToplevelSurface]` (`:1272`), `get_toplevel(&self, &xdg_toplevel::XdgToplevel) -> Option<ToplevelSurface>` (`:1277`), `popup_surfaces` (`:1285`), `get_popup` (`:1290`), `global()` (`:1298`).
- `delegate_xdg_shell!(State);` (`:2161-2183`) — XdgWmBase (global `()`, dispatch `XdgWmBaseUserData`), XdgPositioner(`XdgPositionerUserData`), XdgPopup(`XdgShellSurfaceUserData`), XdgSurface(`XdgSurfaceUserData`), XdgToplevel(`XdgShellSurfaceUserData`).

### 5.3 `ToplevelSurface` (`:1399-1753`, `Clone`, `PartialEq` on wl_surface)
- `alive(&self) -> bool` (`:1415`), `version(&self) -> u32` (`:1420`), `client(&self) -> ShellClient` (`:1425`)
- `send_pending_configure(&self) -> Option<Serial>` (`:1474`) — only sends if `has_pending_changes()`.
- `send_configure(&self) -> Serial` (`:1491`) — always sends; also sends `zxdg_toplevel_decoration_v1.configure(mode)` if decoration object exists and mode changed / never sent (`:1544-1554`); sets `initial_configure_sent = true`.
- `is_initial_configure_sent(&self) -> bool` (`:1571`), `reset_initial_configure_sent(&self)` (`:1591`)
- `ensure_configured(&self) -> bool` (`:1652`) — posts `xdg_surface::Error::NotConstructed` if not.
- `send_close(&self)` (`:1676`), `wl_surface(&self) -> &WlSurface` (`:1682`), `xdg_toplevel(&self) -> &xdg_toplevel::XdgToplevel` (`:1687`)
- `with_pending_state<F, T>(&self, f: F) -> T where F: FnOnce(&mut ToplevelState) -> T` (`:1698`)
- `has_pending_changes(&self) -> bool` (`:1722`), `current_state(&self) -> ToplevelState` (`:1736`), `parent(&self) -> Option<WlSurface>` (`:1750`)

`ToplevelState` (`:863-885`): `size: Option<Size<i32, Logical>>`, `bounds: Option<Size<i32, Logical>>`, `states: ToplevelStateSet`, `fullscreen_output: Option<wl_output::WlOutput>`, `decoration_mode: Option<zxdg_toplevel_decoration_v1::Mode>`, `capabilities: WmCapabilitySet`.
`ToplevelStateSet` (`:907-990`): `contains(xdg_toplevel::State) -> bool`, `set(state) -> bool`, `unset(state) -> bool`.
`XdgToplevelSurfaceData = Mutex<XdgToplevelSurfaceRoleAttributes>` (`:392`) stored in `SurfaceData::data_map`; attrs (`:181-217`, `:344-379`): `configured`, `configure_serial`, `initial_configure_sent`, `server_pending`, `last_acked`, `current: ToplevelState`, `current_serial`, `parent`, `modal`, `title`, `app_id`, `initial_decoration_configure_sent`.
`SurfaceCachedState { geometry: Option<Rectangle<i32, Logical>>, min_size: Size<i32,Logical>, max_size: Size<i32,Logical> }` (`:1059-1078`) — read via `states.cached_state.get::<SurfaceCachedState>().current()`.
`enum Configure { Toplevel(ToplevelConfigure), Popup(PopupConfigure) }` (`:2136-2143`); `ToplevelConfigure { state: ToplevelState, serial: Serial }` (`:165-179`).

### 5.4 `PopupSurface` (`:1775-2130`)
- `alive`, `get_parent_surface(&self) -> Option<WlSurface>` (`:1797`), `client`
- `send_pending_configure(&self) -> Result<Option<Serial>, PopupConfigureError>` (`:1868`), `send_configure(&self) -> Result<Serial, PopupConfigureError>` (`:1889`; errors `AlreadyConfigured` / `NotReactive`), `is_initial_configure_sent` (`:1924`), `send_repositioned(&self, token: u32) -> Serial` (`:1960`), `send_popup_done(&self)` (`:2072`), `wl_surface()` (`:2078`), `xdg_popup()` (`:2083`), `with_pending_state<F,T>(&self, f: F) -> T where F: FnOnce(&mut PopupState) -> T` (`:2094`), `has_pending_changes` (`:2118`).
- `PopupState { positioner: PositionerState, geometry: Rectangle<i32, Logical> }` (`:470-487`).

### 5.5 `PositionerState` (`:491-527`, `Copy`)
Fields: `rect_size: Size<i32,Logical>`, `anchor_rect: Rectangle<i32,Logical>`, `anchor_edges: xdg_positioner::Anchor`, `gravity: xdg_positioner::Gravity`, `constraint_adjustment: xdg_positioner::ConstraintAdjustment`, `offset: Point<i32,Logical>`, `reactive: bool`, `parent_size: Option<Size<i32,Logical>>`, `parent_configure: Option<Serial>`.
- `get_anchor_point(&self) -> Point<i32, Logical>` (`:576`)
- `get_geometry(&self) -> Rectangle<i32, Logical>` (`:638`)
- `get_unconstrained_geometry(self, target: Rectangle<i32, Logical>) -> Rectangle<i32, Logical>` (`:691`) — flip/slide/resize per constraint_adjustment.

### 5.6 Reference handler impl (smallvil `handlers/xdg_shell.rs:30-124`, `191-218`)
```rust
impl XdgShellHandler for Smallvil {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState { &mut self.xdg_shell_state }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window, (0, 0), false);
    }
    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        self.unconstrain_popup(&surface);
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }
    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|state| { state.geometry = positioner.get_geometry(); state.positioner = positioner; });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }
    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) {
        let seat = Seat::from_resource(&seat).unwrap();
        let wl_surface = surface.wl_surface();
        if let Some(start_data) = check_grab(&seat, wl_surface, serial) {
            let pointer = seat.get_pointer().unwrap();
            let window = self.space.elements().find(|w| w.toplevel().unwrap().wl_surface() == wl_surface).unwrap().clone();
            let initial_window_location = self.space.element_location(&window).unwrap();
            let grab = MoveSurfaceGrab { start_data, window, initial_window_location };
            pointer.set_grab(self, grab, serial, Focus::Clear);
        }
    }
    fn resize_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial, edges: xdg_toplevel::ResizeEdge) {
        /* same check_grab; then */
        surface.with_pending_state(|state| { state.states.set(xdg_toplevel::State::Resizing); });
        surface.send_pending_configure();
        let grab = ResizeSurfaceGrab::start(start_data, window, edges.into(), Rectangle::new(initial_window_location, initial_window_size));
        pointer.set_grab(self, grab, serial, Focus::Clear);
    }
    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) { /* TODO popup grabs */ }
}
fn check_grab(seat: &Seat<Smallvil>, surface: &WlSurface, serial: Serial) -> Option<PointerGrabStartData<Smallvil>> {
    let pointer = seat.get_pointer()?;
    if !pointer.has_grab(serial) { return None; }
    let start_data = pointer.grab_start_data()?;
    let (focus, _) = start_data.focus.as_ref()?;
    if !focus.id().same_client_as(&surface.id()) { return None; }
    Some(start_data)
}
```
Initial configure MUST be sent on the first commit (smallvil `handlers/xdg_shell.rs:153-189` `handle_commit`): read `XdgToplevelSurfaceData.initial_configure_sent` via `with_states`; if false call `window.toplevel().unwrap().send_configure()`. For popups: `popups.commit(surface)`; then `if !xdg.is_initial_configure_sent() { xdg.send_configure().expect(..) }`.
Popup unconstraining (`:192-217`): compute `target = output_geo; target.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone())); target.loc -= window_geo.loc;` then `popup.with_pending_state(|s| s.geometry = s.positioner.get_unconstrained_geometry(target))`.
anvil's `grab` impl for popup grabs (`anvil/src/shell/xdg.rs:397-443`): `self.popups.grab_popup(root, kind, &seat, serial)` then `keyboard.set_focus(self, grab.current_grab(), serial); keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial); pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);`.
anvil maximize/fullscreen (`anvil/src/shell/xdg.rs:266-395`): set `state.states.set(Fullscreen|Maximized); state.size = Some(geometry.size); state.fullscreen_output = wl_output;` then `if surface.is_initial_configure_sent() { surface.send_configure(); }`.
anvil's `ack_configure` uses `configure.state.decoration_mode == Some(Mode::ServerSide)` to toggle its SSD (`:250-263`).

---

## 6. `wayland::shell::xdg::decoration` (`src/wayland/shell/xdg/decoration.rs`)
- `XdgDecorationState::new<D>(display: &DisplayHandle) -> XdgDecorationState where D: GlobalDispatch<ZxdgDecorationManagerV1, XdgDecorationManagerGlobalData> + Dispatch<ZxdgDecorationManagerV1, ()> + 'static` (`:117`); `new_with_filter` (`:133`).
- Trait (`:158-167`), all three REQUIRED:
```rust
pub trait XdgDecorationHandler {
    fn new_decoration(&mut self, toplevel: ToplevelSurface);
    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: zxdg_toplevel_decoration_v1::Mode);
    fn unset_mode(&mut self, toplevel: ToplevelSurface);
}
```
- `delegate_xdg_decoration!(State);` (`:173-186`). The dispatch requires `D: XdgShellHandler + XdgDecorationHandler` (`:195-203`).
- The decoration configure is emitted by `ToplevelSurface::send_configure` from `state.decoration_mode.unwrap_or(Mode::ClientSide)` (`xdg/mod.rs:1544-1554`). So **to force server-side decorations**: in all three callbacks do `toplevel.with_pending_state(|s| s.decoration_mode = Some(Mode::ServerSide));` and `if toplevel.is_initial_configure_sent() { toplevel.send_pending_configure(); }`. **To ignore client requests** just never write `ClientSide` in `request_mode`. If you do not create `XdgDecorationState` at all, clients fall back to their own (CSD) behaviour.
- anvil's version (`anvil/src/state.rs:438-471`) defaults to ClientSide and honours the client's request:
```rust
fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
    toplevel.with_pending_state(|state| {
        state.decoration_mode = Some(match mode { DecorationMode::ServerSide => Mode::ServerSide, _ => Mode::ClientSide });
    });
    if toplevel.is_initial_configure_sent() { toplevel.send_pending_configure(); }
}
```

---

## 7. `wayland::dmabuf` (`src/wayland/dmabuf/mod.rs`)

### 7.1 `DmabufHandler` (`:992-1018`)
```rust
pub trait DmabufHandler: BufferHandler {
    fn dmabuf_state(&mut self) -> &mut DmabufState;                                                    // required
    fn dmabuf_imported(&mut self, global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier);  // required
    fn new_surface_feedback(&mut self, _surface: &WlSurface, _global: &DmabufGlobal) -> Option<DmabufFeedback> { None }
}
```
### 7.2 `ImportNotifier` (`:852-989`, `#[must_use]`, warns on drop if unused)
- `client(&self) -> Option<Client>` (`:874`)
- `successful<D>(self) -> Result<WlBuffer, InvalidId> where D: Dispatch<ZwpLinuxBufferParamsV1, DmabufParamsData> + Dispatch<WlBuffer, Dmabuf> + BufferHandler + DmabufHandler + 'static` (`:881`) — creates the wl_buffer (for `create`) or returns the existing one (for `create_immed`).
- `incomplete(self)`, `invalid_dimensions(self)`, `invalid_format(self)`, `failed(self)` (`:928-967`).
Typical impl (your Vulkan renderer must attempt `import_dmabuf` here, then `notifier.successful::<State>()` or `notifier.failed()`).

### 7.3 `DmabufState` (`:579-793`)
- `new() -> DmabufState` (`:588`)
- `create_global<D>(&mut self, display, formats: impl IntoIterator<Item = Format>) -> DmabufGlobal` (`:598`) — version 3, no feedback. Bound `D: GlobalDispatch<ZwpLinuxDmabufV1, DmabufGlobalData> + BufferHandler + DmabufHandler + 'static`.
- `create_global_with_filter<D, F>(...)` (`:620`)
- `create_global_with_default_feedback<D>(&mut self, display: &DisplayHandle, default_feedback: &DmabufFeedback) -> DmabufGlobal` (`:645`) — version 5 (feedback protocol). Same `D` bound.
- `create_global_with_filter_and_default_feedback<D, F>(display, default_feedback, filter: F) where F: for<'c> Fn(&'c Client) -> bool + Send + Sync + 'static` (`:666`)
- `set_default_feedback(&self, global: &DmabufGlobal, default_feedback: &DmabufFeedback)` (`:751`)
- `disable_global<D: 'static>(&mut self, display, global: &DmabufGlobal)` (`:776`), `destroy_global<D: 'static>(&mut self, display, global: DmabufGlobal)` (`:786`)
- `DmabufGlobal` is `Copy + Eq + Hash` (`:844-847`).
### 7.4 Feedback
- `DmabufFeedbackBuilder::new(main_device: libc::dev_t, formats: impl IntoIterator<Item = Format>) -> Self` (`:315`)
- `add_preference_tranche(self, target_device: libc::dev_t, flags: Option<zwp_linux_dmabuf_feedback_v1::TrancheFlags>, formats: impl IntoIterator<Item = Format>) -> Self` (`:341`) — for direct scanout pass `Some(TrancheFlags::Scanout)` with the plane-supported formats.
- `build(self) -> Result<DmabufFeedback, std::io::Error>` (`:390`) — creates the sealed memfd format table.
- `DmabufFeedback` (`:430`, `Clone + PartialEq`): `send(&self, feedback: &ZwpLinuxDmabufFeedbackV1)` (`:449`).
- `SurfaceDmabufFeedbackState::from_states(states: &SurfaceData) -> Option<&Self>` (`:505`), `set_feedback(&self, &DmabufFeedback)` (`:513`) — used by `send_dmabuf_feedback_surface_tree`.
- `get_dmabuf(buffer: &wl_buffer::WlBuffer) -> Result<&Dmabuf, UnmanagedResource>` (`:1029`).
- `delegate_dmabuf!(State);` (`:1037-1064`) — ZwpLinuxDmabufV1 (global `DmabufGlobalData`, dispatch `DmabufData`), ZwpLinuxBufferParamsV1(`DmabufParamsData`), WlBuffer(`Dmabuf`), ZwpLinuxDmabufFeedbackV1(`DmabufFeedbackData`).
- Per-frame selection helper: `smithay::backend::renderer::element::utils::select_dmabuf_feedback<'a>(element: impl Into<Id>, render_element_states: &RenderElementStates, default_feedback: &'a DmabufFeedback, scanout_feedback: &'a DmabufFeedback) -> &'a DmabufFeedback` (`src/backend/renderer/element/utils/wayland.rs:11-16`). anvil wraps both in `SurfaceDmabufFeedback { render_feedback, scanout_feedback }` (`anvil/src/state.rs:1039-1043`).

---

## 8. `wayland::drm_syncobj` (`src/wayland/drm_syncobj/mod.rs`)
- `supports_syncobj_eventfd(device: &DrmDeviceFd) -> bool` (`:69-76`) — check before creating the global.
- `pub trait DrmSyncobjHandler { fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState>; }` (`:79-82`) — returns `Option` so the global can be "orphaned".
- `DrmSyncobjState::new<D>(display: &DisplayHandle, import_device: DrmDeviceFd) -> Self where D: GlobalDispatch<WpLinuxDrmSyncobjManagerV1, DrmSyncobjGlobalData> + 'static` (`:132`); `new_with_filter<D,F>` (`:143`); `update_device(&mut self, DrmDeviceFd)` (`:167`); `into_global(self) -> GlobalId` (`:180`).
- `DrmSyncobjCachedState { acquire_point: Option<DrmSyncPoint>, release_point: Option<DrmSyncPoint> }` (`:91-97`), a `Cacheable` in `states.cached_state`. Read the pending acquire point in a pre-commit hook: `states.cached_state.get::<DrmSyncobjCachedState>().pending().acquire_point` (anvil `shell/mod.rs:123-129`); `DrmSyncPoint::generate_blocker(&self) -> io::Result<(DrmSyncPointBlocker, DrmSyncPointSource)>` (`sync_point.rs:176`); `release_point.signal()` when done with the buffer.
- Dispatch bounds: `D: Dispatch<WpLinuxDrmSyncobjSurfaceV1, DrmSyncobjSurfaceData> + Dispatch<WpLinuxDrmSyncobjTimelineV1, DrmSyncobjTimelineData> + DrmSyncobjHandler` (`:280-285`).
- `delegate_drm_syncobj!(State);` (`:500-515`).

---

## 9. `wayland::output` (`src/wayland/output/mod.rs`) + `smithay::output::Output` (`src/output.rs`)
- `OutputManagerState::new() -> Self` (`:119`) / `new_with_xdg_output<D>(display) -> Self where D: GlobalDispatch<WlOutput, WlOutputData> + GlobalDispatch<ZxdgOutputManagerV1, ()> + 'static` (`:126`).
- `pub trait OutputHandler { fn output_bound(&mut self, _output: Output, _wl_output: WlOutput) {} }` (`:112-115`) — empty impl is fine.
- `Output::create_global<D>(&self, display: &DisplayHandle) -> GlobalId where D: GlobalDispatch<WlOutput, WlOutputData> + 'static` (`:201`) — wl_output v4.
- `Output::from_resource(output: &WlOutput) -> Option<Output>` (`:212`), `owns`, `client_outputs(&self, client: &Client) -> impl Iterator<Item = WlOutput>` (`:272`), `enter(&self, &WlSurface)`/`leave` (`:285`, `:306`).
- `delegate_output!(State);` (`:332-351`).
- `src/output.rs`: `Mode { size: Size<i32, Physical>, refresh: i32 /* mHz */ }` (`:79-86`), `PhysicalProperties { size: Size<i32, Raw>, subpixel: Subpixel, make: String, model: String }` (`:161-170`), `enum Scale { Integer(i32), Fractional(f64), Custom { advertised_integer: i32, fractional: f64 } }` (`:174-181`) with `integer_scale()`/`fractional_scale()` (`:194`, `:205`), `Output::new(name: String, physical: PhysicalProperties) -> Output` (`:258`), `set_preferred(&self, Mode)` (`:291`), `add_mode` (`:300`), `current_mode() -> Option<Mode>` (`:308`), `current_transform() -> Transform` (`:318`), `current_scale() -> Scale` (`:323`), `current_location()` (`:328`), `name() -> String` (`:333`), `change_current_state(&self, new_mode: Option<Mode>, new_transform: Option<Transform>, new_scale: Option<Scale>, new_location: Option<Point<i32, Logical>>)` (`:377`), `user_data() -> &UserDataMap` (`:408`), `downgrade() -> WeakOutput` (`:413`).

---

## 10. Seat / `SeatHandler` / `WaylandFocus`

### 10.1 `SeatHandler` (`src/input/mod.rs:145-164`)
```rust
pub trait SeatHandler: Sized {
    type KeyboardFocus: KeyboardTarget<Self> + 'static;
    type PointerFocus: PointerTarget<Self> + 'static;
    type TouchFocus: TouchTarget<Self> + 'static;
    fn seat_state(&mut self) -> &mut SeatState<Self>;                                            // required
    fn focus_changed(&mut self, _seat: &Seat<Self>, _focused: Option<&Self::KeyboardFocus>) {}
    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
    fn led_state_changed(&mut self, _seat: &Seat<Self>, _led_state: LedState) {}
}
```
`WlSurface` implements `KeyboardTarget<D>` (`src/wayland/seat/keyboard.rs:167`, bound `D: SeatHandler + 'static`), `PointerTarget<D>` (`seat/pointer.rs:236-239`, same bound) and `TouchTarget<D>` (`seat/touch.rs:58`), so the simplest choice is `type KeyboardFocus = WlSurface; type PointerFocus = WlSurface; type TouchFocus = WlSurface;` (smallvil `handlers/mod.rs:21-23`). `Window` does NOT implement `KeyboardTarget` — anvil wraps it in `KeyboardFocusTarget::Window(Window)` and forwards to `w.toplevel().wl_surface()` (`anvil/src/focus.rs:273-357`).

### 10.2 `SeatState` / `Seat` (`src/input/mod.rs`)
- `SeatState::new() -> Self` (`:307`); `new_seat<N: Into<String>>(&mut self, name: N) -> Seat<D>` (`:312`, non-wayland).
- `SeatState::new_wl_seat<N>(&mut self, display: &DisplayHandle, name: N) -> Seat<D> where D: GlobalDispatch<WlSeat, SeatGlobalData<D>> + SeatHandler + 'static, D::PointerFocus: WaylandFocus, D::KeyboardFocus: WaylandFocus, N: Into<String>` (`src/wayland/seat/mod.rs:167-180`) — wl_seat v9.
- `Seat::add_pointer(&mut self) -> PointerHandle<D>` (`:429`), `get_pointer(&self) -> Option<PointerHandle<D>>` (`:446`), `remove_pointer` (`:454`).
- `Seat::add_keyboard(&mut self, xkb_config: keyboard::XkbConfig<'_>, repeat_delay: i32, repeat_rate: i32) -> Result<KeyboardHandle<D>, KeyboardError>` (`:561-566`), `get_keyboard(&self) -> Option<KeyboardHandle<D>>` (`:583`), `remove_keyboard` (`:591`).
- `add_touch(&mut self) -> TouchHandle<D>` (`:627`), `get_touch` (`:658`), `name(&self) -> &str` (`:675`), `user_data(&self) -> &UserDataMap` (`:342`), `downgrade() -> WeakSeat<D>` (`:211`).
- Wayland-only (`src/wayland/seat/mod.rs`): `Seat::owns(&self, &WlSeat) -> bool` (`:185`), `Seat::from_resource(seat: &WlSeat) -> Option<Self>` (`:191`), `client_seats(&self, &Client) -> Vec<WlSeat>` (`:198`), `global() -> Option<GlobalId>` (`:211`).
- `delegate_seat!(State);` (`seat/mod.rs:229-248`) — note it substitutes `$ty` into `SeatState<$ty>`; the generic form is `delegate_seat!(@<BackendData: Backend + 'static> AnvilState<BackendData>);`. Dispatch of `WlSeat` additionally requires `D: CompositorHandler` (`:257`) because pointers/touch need the client scale.
### 10.3 `WaylandFocus` (`src/wayland/seat/mod.rs:98-113`)
```rust
pub trait WaylandFocus {
    fn wl_surface(&self) -> Option<Cow<'_, wl_surface::WlSurface>>;
    fn same_client_as(&self, object_id: &ObjectId) -> bool { self.wl_surface().map(|s| s.id().same_client_as(object_id)).unwrap_or(false) }
}
impl WaylandFocus for wl_surface::WlSurface { fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> { Some(Cow::Borrowed(self)) } }   // :115-120
```
`Window` implements `WaylandFocus` (`desktop/wayland/window.rs:398-407`).
### 10.4 Reference impl (smallvil `handlers/mod.rs:20-38`)
```rust
impl SeatHandler for Smallvil {
    type KeyboardFocus = WlSurface; type PointerFocus = WlSurface; type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Smallvil> { &mut self.seat_state }
    fn cursor_image(&mut self, _seat: &Seat<Self>, _image: CursorImageStatus) {}
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client);
    }
}
delegate_seat!(Smallvil);
```
anvil stores `cursor_status: CursorImageStatus` from `cursor_image` and renders it (`anvil/src/state.rs:284-286`).

---

## 11. Selection / data device (`src/wayland/selection/`)
- `SelectionHandler` (`selection/mod.rs:31-53`): `type SelectionUserData: Clone + Send + Sync + 'static;` (use `()`), optional `new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, seat: Seat<Self>) {}`, `send_selection(&mut self, ty, mime_type: String, fd: OwnedFd, seat, user_data: &Self::SelectionUserData) {}`. `enum SelectionTarget { Primary, Clipboard }` (`:57-62`).
- `DataDeviceHandler: Sized + SelectionHandler + ClientDndGrabHandler + ServerDndGrabHandler` (`data_device/mod.rs:114-122`): required `fn data_device_state(&self) -> &DataDeviceState;`, optional `action_choice(&mut self, available: DndAction, preferred: DndAction) -> DndAction`.
- `ClientDndGrabHandler: SeatHandler + Sized` (`:126-148`): optional `started(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>, seat: Seat<Self>) {}`, `dropped(&mut self, target: Option<WlSurface>, validated: bool, seat: Seat<Self>) {}`.
- `ServerDndGrabHandler: SeatHandler` (`:152-192`): all optional: `accept`, `action`, `dropped`, `cancelled`, `send(&mut self, mime_type: String, fd: OwnedFd, seat: Seat<Self>)`, `finished`.
- `DataDeviceState::new<D>(display) -> Self where D: GlobalDispatch<WlDataDeviceManager, ()> + 'static, D: DataDeviceHandler` (`:202`) — v3.
- `set_data_device_focus<D>(dh: &DisplayHandle, seat: &Seat<D>, client: Option<Client>) where D: SeatHandler + DataDeviceHandler + 'static` (`:244`) — call from `SeatHandler::focus_changed`.
- `delegate_data_device!(State);` (`:506-522`).
- Minimal impls (smallvil `handlers/mod.rs:44-57`): `impl SelectionHandler for Smallvil { type SelectionUserData = (); }`, `impl DataDeviceHandler for Smallvil { fn data_device_state(&self) -> &DataDeviceState { &self.data_device_state } }`, `impl ClientDndGrabHandler for Smallvil {}`, `impl ServerDndGrabHandler for Smallvil {}`.

---

## 12. presentation / fractional_scale / viewporter / wlr_layer
- `PresentationState::new<D>(display: &DisplayHandle, clk_id: u32) -> Self where D: GlobalDispatch<WpPresentation, u32> + Dispatch<WpPresentation, u32> + Dispatch<WpPresentationFeedback, ()> + 'static` (`presentation/mod.rs:97`); anvil passes `clock.id() as u32` from `Clock::<Monotonic>::new()` (`anvil/src/state.rs:559`). No handler trait. `delegate_presentation!(State);` (`:351-364`). `enum Refresh { Unknown, Variable(Duration), Fixed(Duration) }` (`:202-212`). `PresentationFeedbackCallback::presented(self, output: &Output, time: impl Into<Duration>, refresh: Refresh, seq: u64, flags: wp_presentation_feedback::Kind)` (`:233`). Feedback is collected per-surface by the desktop utils (§16).
- `FractionalScaleManagerState::new<D>(display) -> Self where D: GlobalDispatch<WpFractionalScaleManagerV1, ()> + Dispatch<WpFractionalScaleManagerV1, ()> + Dispatch<WpFractionalScaleV1, Weak<WlSurface>> + 'static, D: FractionalScaleHandler` (`fractional_scale/mod.rs:82`). `pub trait FractionalScaleHandler { fn new_fractional_scale(&mut self, _surface: WlSurface) {} }` (`:213-216`). `with_fractional_scale<F,T>(states: &SurfaceData, f: F) -> T where F: FnOnce(&mut FractionalScaleState) -> T` (`:254`); `FractionalScaleState::set_preferred_scale(&mut self, scale: f64)` (`:238`). `delegate_fractional_scale!(State);` (`:268-281`). anvil's `new_fractional_scale` (`state.rs:474-522`) picks `surface_primary_scanout_output` or the first space output and sets `output.current_scale().fractional_scale()`.
- `ViewporterState::new<D>(display) -> Self where D: GlobalDispatch<WpViewporter, ()> + Dispatch<WpViewporter, ()> + Dispatch<WpViewport, ViewportState> + 'static` (`viewporter/mod.rs:81`). No handler trait, but `Dispatch<WpViewport>` requires `D: CompositorHandler` (`:196`). `delegate_viewporter!(State);` (`:433-446`). `ViewportCachedState { src: Option<Rectangle<f64, Logical>>, dst: Option<Size<i32, Logical>> }` + `size()` (`:393-415`), `ensure_viewport_valid(states, buffer_size) -> bool` (`:356`).
- wlr_layer (skip detail): `WlrLayerShellState::new<D>(display)` (`shell/wlr_layer/mod.rs:227`), `trait WlrLayerShellHandler { fn shell_state(&mut self) -> &mut WlrLayerShellState; fn new_layer_surface(&mut self, surface: LayerSurface, output: Option<WlOutput>, layer: Layer, namespace: String); fn layer_destroyed(&mut self, surface: LayerSurface) {} }` (`:268-291`), `delegate_layer_shell!` (`:524`). `layer_map_for_output(&Output)` + `LayerSurface::new(surface, namespace)` in `desktop`.

---

## 13. Complete list of `delegate_*!` macros in 0.7 (all `#[macro_export]`, all accept `Type` or `@<Generics> Type<..>`)
`grep -rn "macro_rules! delegate_" src/` gives (file:line):
`delegate_alpha_modifier` (alpha_modifier/mod.rs:182), `delegate_commit_timing` (commit_timing/mod.rs:443), `delegate_compositor` (compositor/mod.rs:728), `delegate_content_type` (content_type/mod.rs:179), `delegate_cursor_shape` (cursor_shape.rs:362), `delegate_dmabuf` (dmabuf/mod.rs:1037), `delegate_drm_lease` (drm_lease/mod.rs:976), `delegate_drm_syncobj` (drm_syncobj/mod.rs:500), `delegate_fifo` (fifo/mod.rs:394), `delegate_foreign_toplevel_list` (foreign_toplevel_list/mod.rs:507), `delegate_fractional_scale` (fractional_scale/mod.rs:268), `delegate_idle_inhibit` (idle_inhibit/mod.rs:138), `delegate_idle_notify` (idle_notify/mod.rs:371), `delegate_input_method_manager` (input_method/mod.rs:242), `delegate_keyboard_shortcuts_inhibit` (keyboard_shortcuts_inhibit/mod.rs:244), `delegate_output` (output/mod.rs:332), `delegate_pointer_constraints` (pointer_constraints.rs:558), `delegate_pointer_gestures` (pointer_gestures.rs:594), `delegate_presentation` (presentation/mod.rs:351), `delegate_relative_pointer` (relative_pointer.rs:284), `delegate_seat` (seat/mod.rs:229), `delegate_security_context` (security_context/mod.rs:233), `delegate_data_device` (selection/data_device/mod.rs:506), `delegate_ext_data_control` (selection/ext_data_control/mod.rs:240), `delegate_primary_selection` (selection/primary_selection/mod.rs:395), `delegate_data_control` (selection/wlr_data_control/mod.rs:245), `delegate_session_lock` (session_lock/mod.rs:227), `delegate_kde_decoration` (shell/kde/decoration.rs:137), `delegate_layer_shell` (shell/wlr_layer/mod.rs:524), `delegate_xdg_decoration` (shell/xdg/decoration.rs:173), `delegate_xdg_dialog` (shell/xdg/dialog.rs:134), `delegate_xdg_shell` (shell/xdg/mod.rs:2161), `delegate_shm` (shm/mod.rs:504), `delegate_single_pixel_buffer` (single_pixel_buffer/mod.rs:148), `delegate_tablet_manager` (tablet_manager/mod.rs:225), `delegate_text_input_manager` (text_input/mod.rs:177), `delegate_viewporter` (viewporter/mod.rs:433), `delegate_virtual_keyboard_manager` (virtual_keyboard/mod.rs:178), `delegate_xdg_activation` (xdg_activation/mod.rs:286), `delegate_xdg_foreign` (xdg_foreign/mod.rs:137), `delegate_xdg_system_bell` (xdg_system_bell.rs:100), `delegate_xdg_toplevel_icon` (xdg_toplevel_icon.rs:390), `delegate_xdg_toplevel_tag` (xdg_toplevel_tag.rs:183), `delegate_xwayland_keyboard_grab` (xwayland_keyboard_grab.rs:249), `delegate_xwayland_shell` (xwayland_shell.rs:312).

Invocation grammar (identical for every macro): `($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty)`, i.e. `delegate_x!(MyState);` or `delegate_x!(@<B: Backend + 'static> MyState<B>);`. All are invoked with the crate prefix `smithay::delegate_x!` or via `use smithay::{delegate_x, ...}`.

---

## 14. Input backend events (`src/backend/input/mod.rs`)
- `pub trait Device: PartialEq + Eq + Hash { fn id(&self) -> String; fn name(&self) -> String; fn has_capability(&self, capability: DeviceCapability) -> bool; fn usb_id(&self) -> Option<(u32, u32)>; fn syspath(&self) -> Option<PathBuf>; }` (`:20-37`)
- `enum DeviceCapability { Keyboard, Pointer, Touch, TabletTool, TabletPad, Gesture, Switch }` (`:42-50`)
- `pub trait Event<B: InputBackend> { fn time_msec(&self) -> u32 { (self.time() / 1000) as u32 } fn time(&self) -> u64; fn device(&self) -> B::Device; }` (`:53-69`) — `time()` is microseconds.
- `enum KeyState { Released, Pressed }` (`:92-97`)
- `pub trait KeyboardKeyEvent<B>: Event<B> { fn key_code(&self) -> Keycode; fn state(&self) -> KeyState; fn count(&self) -> u32; }` (`:100-114`); `Keycode` is `xkeysym::KeyCode` (re-exported `:5`), already evdev+8.
- `enum MouseButton { Left, Middle, Right, Back, Forward }` (`:133-144`, `#[non_exhaustive]`); `enum ButtonState { Released, Pressed }` (`:148-153`)
- `pub trait PointerButtonEvent<B>: Event<B> { fn button(&self) -> Option<MouseButton> {..} fn button_code(&self) -> u32; fn state(&self) -> ButtonState; }` (`:156-191`) — `button_code` is the linux input code (BTN_LEFT = 0x110).
- `enum Axis { Vertical, Horizontal }` (`:320-325`); `enum AxisSource { Finger, Continuous, Wheel, WheelTilt }` (`:329-358`); `enum AxisRelativeDirection { Identical, Inverted }` (`:362-367`).
- `pub trait PointerAxisEvent<B>: Event<B> { fn amount(&self, axis: Axis) -> Option<f64>; fn amount_v120(&self, axis: Axis) -> Option<f64>; fn source(&self) -> AxisSource; fn relative_direction(&self, axis: Axis) -> AxisRelativeDirection; }` (`:381-397`)
- `pub trait PointerMotionEvent<B>: Event<B> { fn delta(&self) -> Point<f64, Logical> {..} fn delta_unaccel(&self) -> Point<f64, Logical> {..} fn delta_x(&self) -> f64; fn delta_y(&self) -> f64; fn delta_x_unaccel(&self) -> f64; fn delta_y_unaccel(&self) -> f64; }` (`:418-440`)
- `pub trait PointerMotionAbsoluteEvent<B>: AbsolutePositionEvent<B> {}` (`:461`); `pub trait AbsolutePositionEvent<B>: Event<B> { fn position(&self) -> Point<f64, Raw>; fn x(&self) -> f64; fn y(&self) -> f64; fn position_transformed(&self, coordinate_space: Size<i32, Logical>) -> Point<f64, Logical>; fn x_transformed(&self, width: i32) -> f64; fn y_transformed(&self, height: i32) -> f64; }` (`:465-500`)
- Gesture traits (`:203-316`): `GestureBeginEvent::fingers() -> u32`, `GestureEndEvent::cancelled() -> bool`, `GestureSwipeUpdateEvent::delta_x/delta_y/delta()`, `GesturePinchUpdateEvent::{delta_x,delta_y,scale,rotation,delta}`.
- Touch traits (`:545-575`): `TouchEvent::slot() -> TouchSlot`, `TouchDownEvent/TouchMotionEvent: TouchEvent + AbsolutePositionEvent`, `TouchUpEvent`, `TouchCancelEvent`, `TouchFrameEvent`.
- `pub trait InputBackend: Sized` (`:627-679`) with associated types `Device, KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, PointerMotionAbsoluteEvent, GestureSwipe{Begin,Update,End}Event, GesturePinch{Begin,Update,End}Event, GestureHold{Begin,End}Event, Touch{Down,Up,Motion,Cancel,Frame}Event, TabletTool{Axis,Proximity,Tip,Button}Event, SwitchToggleEvent, SpecialEvent`.
- `pub enum InputEvent<B: InputBackend>` (`:683-820`): `DeviceAdded { device: B::Device }`, `DeviceRemoved { device }`, `Keyboard { event: B::KeyboardKeyEvent }`, `PointerMotion { event }`, `PointerMotionAbsolute { event }`, `PointerButton { event }`, `PointerAxis { event }`, `GestureSwipeBegin/Update/End { event }`, `GesturePinchBegin/Update/End { event }`, `GestureHoldBegin/End { event }`, `TouchDown/Motion/Up/Cancel/Frame { event }`, `TabletToolAxis/Proximity/Tip/Button { event }`, `SwitchToggle { event }`, `Special(B::SpecialEvent)`.
- libinput backend (`src/backend/libinput/mod.rs`): `LibinputInputBackend::new(context: libinput::Libinput) -> Self` (`:39`), `impl InputBackend for LibinputInputBackend` (`:583`), `impl EventSource for LibinputInputBackend { type Event = InputEvent<LibinputInputBackend>; type Metadata = (); type Ret = (); type Error = io::Error; }` (`:707-711`), `LibinputSessionInterface<S: Session>` with `impl<S: Session> From<S>` (`:676-683`). anvil setup (`anvil/src/udev.rs:286-313`):
```rust
let mut libinput_context = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(state.backend_data.session.clone().into());
libinput_context.udev_assign_seat(&state.seat_name).unwrap();
let libinput_backend = LibinputInputBackend::new(libinput_context.clone());
event_loop.handle().insert_source(libinput_backend, move |mut event, _, data| {
    if let InputEvent::DeviceAdded { device } = &mut event {
        if device.has_capability(DeviceCapability::Keyboard) {
            if let Some(led_state) = data.seat.get_keyboard().map(|keyboard| keyboard.led_state()) { device.led_update(led_state.into()); }
            data.backend_data.keyboards.push(device.clone());
        }
    } else if let InputEvent::DeviceRemoved { ref device } = event { /* retain */ }
    data.process_input_event(&dh, event)
}).unwrap();
```
Session events are `smithay::backend::session::Event { PauseSession, ActivateSession }` (`src/backend/session/mod.rs:63-69`), on which anvil calls `libinput_context.suspend()` / `resume()` (`udev.rs:318-335`).

---

## 15. Keyboard (`src/input/keyboard/mod.rs`, `modifiers_state.rs`, `xkb_config.rs`)

### 15.1 Re-exports (`keyboard/mod.rs:18`, `:30`, `:33`)
```rust
pub use xkbcommon::xkb::{self, keysyms, Keycode, Keysym};   // Keysym = xkeysym::Keysym, Keycode = xkeysym::KeyCode
pub use modifiers_state::{ModifiersState, SerializedMods};
pub use xkb_config::XkbConfig;
```
`Keysym` (xkeysym 0.2.1 `lib.rs:108`) is `pub struct Keysym(RawKeysym)` with `const fn new(raw: u32)` (`:121`), `const fn raw(self) -> u32` (`:126`), `fn key_char(self) -> Option<char>` (`:181`), and associated consts e.g. `Keysym::E` (= 0x45, `automatically_generated.rs:5958`), `Keysym::e` (= 0x65, `:6024`), `Keysym::Q`/`Keysym::q`, `Keysym::Escape`, `Keysym::BackSpace`, `Keysym::Return`, `Keysym::XF86_Switch_VT_1`. The `keysyms` module has the `u32` forms `keysyms::KEY_E = 0x0045`, `KEY_e = 0x0065`, `KEY_XF86Switch_VT_1 = 0x1008_FE01` (xkbcommon `xkb/keysyms.rs:678,744,4511`); anvil compares with `keysym.raw()` (`input_handler.rs:1295`).

### 15.2 `XkbConfig<'a>` (`xkb_config.rs:12-30`, `#[derive(Clone, Debug, Default)]`)
```rust
pub struct XkbConfig<'a> { pub rules: &'a str, pub model: &'a str, pub layout: &'a str, pub variant: &'a str, pub options: Option<String> }
```
Empty strings / `None` mean "use `XKB_DEFAULT_*` env / xkbcommon defaults" (doc `:3-11`). Compiled with `xkb::Keymap::new_from_names` (`:33-44`).

### 15.3 `ModifiersState` (`modifiers_state.rs:9-35`, `Copy + Default + Eq + Hash`)
```rust
pub struct ModifiersState {
    pub ctrl: bool, pub alt: bool, pub shift: bool, pub caps_lock: bool,
    pub logo: bool, pub num_lock: bool, pub iso_level3_shift: bool, pub iso_level5_shift: bool,
    pub serialized: SerializedMods,   // { depressed: u32, latched: u32, locked: u32, layout_effective: u32 }  (:120-130)
}
```
Fields are computed with `state.mod_name_is_active(&xkb::MOD_NAME_{CTRL,ALT,SHIFT,CAPS,LOGO,NUM,ISO_LEVEL3_SHIFT,MOD3}, STATE_MODS_EFFECTIVE)` (`:39-50`). `logo` is the Super/Windows key.

### 15.4 `KeysymHandle<'a>` (`keyboard/mod.rs:386-476`)
- `xkb(&self) -> &Mutex<Xkb>` (`:399`)
- `modified_sym(&self) -> Keysym` (`:409`) = `state.key_get_one_sym(keycode)` — keysym AFTER applying the current modifier state. With Shift held, the `E` key yields `Keysym::E` (uppercase, 0x45); without Shift it yields `Keysym::e` (0x65). With Caps Lock on it also yields `E`.
- `modified_syms(&self) -> Vec<Keysym>` (`:414`)
- `raw_syms(&self) -> Vec<Keysym>` (`:419`) = `keymap.key_get_syms_by_level(keycode, current_layout, level 0)` — level-0 keysyms ignoring modifiers: `[Keysym::e]` regardless of Shift.
- `raw_latin_sym_or_raw_current_sym(&self) -> Option<Keysym>` (`:433-470`): takes the first level-0 keysym of the current layout; if it is ASCII (or non-printable) returns it (`Keysym::e`, even when Shift is down); otherwise (e.g. Cyrillic layout) scans the other layouts for one whose level-0 keysym is a printable ASCII char and returns that; else returns the base sym. This is the right function for layout-independent shortcuts.
- `raw_code(&self) -> Keycode` (`:473`)

### 15.5 `FilterResult<T>` (`:549-555`)
```rust
pub enum FilterResult<T> { Forward, Intercept(T) }
```
Semantics (from `KeyboardHandle::input`, `:948-969`): the filter runs AFTER the xkb state is updated for this key (`input_intercept`, `:978-1008`: `key_input` updates pressed_keys + mods, then the filter is called with the NEW `&ModifiersState` and a `KeysymHandle`). If it returns `Intercept(v)`, `input()` returns `Some(v)` and the key is NOT sent to the focused client (nor tracked in `forwarded_pressed_keys`). If `Forward`, `input_forward` (`:1013-1043`) records the key in `forwarded_pressed_keys` and delivers `key` (+ `modifiers` if they changed) through the active `KeyboardGrab` to the focus; `input()` returns `None`. Note: modifier keys themselves (Shift/Super) pass through the filter too; if you intercept them the client never sees the modifier press.

### 15.6 `KeyboardHandle<D>` (`:640-1193`, `Clone + PartialEq`)
```rust
pub fn input<T, F>(&self, data: &mut D, keycode: Keycode, state: KeyState, serial: Serial, time: u32, filter: F) -> Option<T>
where F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> FilterResult<T>;                     // :948-959
pub fn input_intercept<T, F>(&self, data: &mut D, keycode: Keycode, state: KeyState, filter: F) -> (T, bool) where F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> T;  // :978
pub fn input_forward(&self, data: &mut D, keycode: Keycode, state: KeyState, serial: Serial, time: u32, mods_changed: bool);  // :1013
pub fn set_focus(&self, data: &mut D, focus: Option<<D as SeatHandler>::KeyboardFocus>, serial: Serial);  // :1052
pub fn current_focus(&self) -> Option<D::KeyboardFocus>            // :1184 (requires KeyboardFocus: Clone)
pub fn is_focused(&self) -> bool                                    // :1138
pub fn pressed_keys(&self) -> HashSet<Keycode>                      // :1062
pub fn with_pressed_keysyms<F, R>(&self, f: F) -> R where F: FnOnce(Vec<KeysymHandle<'_>>) -> R, R: 'static   // :1068
pub fn modifier_state(&self) -> ModifiersState                      // :1088
pub fn set_modifier_state(&self, mods_state: ModifiersState) -> u32 // :1093
pub fn led_state(&self) -> LedState                                 // :1133
pub fn change_repeat_info(&self, rate: i32, delay: i32)             // :1144
pub fn set_keymap_from_string(&self, data: &mut D, keymap: String) -> Result<(), Error>   // :810
pub fn set_xkb_config(&self, data: &mut D, xkb_config: XkbConfig<'_>) -> Result<(), Error> // :828
pub fn with_xkb_state<F, T>(&self, data: &mut D, callback: F) -> T where F: FnMut(XkbContext<'_>) -> T  // :843 (layout switching: XkbContext::set_layout/cycle_next_layout/cycle_prev_layout :495-530)
pub fn set_grab<G: KeyboardGrab<D> + 'static>(&self, data: &mut D, grab: G, serial: Serial)  // :883
pub fn unset_grab(&self, data: &mut D)  // :892   pub fn has_grab(&self, serial) -> bool // :901   pub fn is_grabbed(&self) -> bool // :910
pub fn grab_start_data(&self) -> Option<GrabStartData<D>>  // :916    pub fn last_enter(&self) -> Option<Serial>  // :1163 (wayland_frontend)
```
`enum Error { BadKeymap, IoError(io::Error) }` (`:344-351`). `LedState { num: Option<bool>, caps: Option<bool>, scroll: Option<bool> }` (`:105-112`). `Layout(pub xkb::LayoutIndex)` (`:546`).

### 15.7 `KeyboardTarget<D>` (`:36-70`) — must be implemented by `SeatHandler::KeyboardFocus`
```rust
pub trait KeyboardTarget<D>: IsAlive + PartialEq + Clone + fmt::Debug + Send where D: SeatHandler {
    fn enter(&self, seat: &Seat<D>, data: &mut D, keys: Vec<KeysymHandle<'_>>, serial: Serial);
    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial);
    fn key(&self, seat: &Seat<D>, data: &mut D, key: KeysymHandle<'_>, state: KeyState, serial: Serial, time: u32);
    fn modifiers(&self, seat: &Seat<D>, data: &mut D, modifiers: ModifiersState, serial: Serial);
    fn replace(&self, replaced: D::KeyboardFocus, seat: &Seat<D>, data: &mut D, keys: Vec<KeysymHandle<'_>>, modifiers: ModifiersState, serial: Serial) { leave(replaced); enter(self); modifiers(self) }  // default
}
```
`KeyboardGrab<D>: Downcast` (`:594-625`): `input(&mut self, data, handle: &mut KeyboardInnerHandle<'_, D>, keycode, state, modifiers: Option<ModifiersState>, serial, time)`, `set_focus(&mut self, data, handle, focus: Option<D::KeyboardFocus>, serial)`, `start_data(&self) -> &GrabStartData<D>` (`GrabStartData { focus: Option<D::KeyboardFocus> }` `:558-561`), `unset(&mut self, data)`.

### 15.8 Super+Shift+E → exit, precisely
```rust
InputEvent::Keyboard { event } => {
    let serial = SERIAL_COUNTER.next_serial();          // smithay::utils::SERIAL_COUNTER (utils/serial.rs:6, next_serial :90)
    let time = Event::time_msec(&event);
    let keyboard = self.seat.get_keyboard().unwrap();
    let quit = keyboard.input::<bool, _>(self, event.key_code(), event.state(), serial, time,
        |_state, mods: &ModifiersState, handle: KeysymHandle<'_>| {
            // With Super+Shift held: handle.modified_sym() == Keysym::E (0x45, shifted),
            //                        handle.raw_syms() == vec![Keysym::e], 
            //                        handle.raw_latin_sym_or_raw_current_sym() == Some(Keysym::e) (0x65, layout-independent).
            let sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or_else(|| handle.modified_sym());
            if event.state() == KeyState::Pressed && mods.logo && mods.shift && sym == Keysym::e {
                FilterResult::Intercept(true)
            } else { FilterResult::Forward }
        });
    if quit == Some(true) { self.loop_signal.stop(); }
}
```
If you instead compare `handle.modified_sym()` you must test `== Keysym::E` (anvil does exactly this: `modifiers.logo && modifiers.shift && keysym == Keysym::M` with `let keysym = handle.modified_sym();`, `input_handler.rs:167,1312`). anvil also keeps `suppressed_keys: Vec<Keysym>` so that the *release* of an intercepted key is also intercepted (`:180-207`) — otherwise the client gets a release without a press.

---

## 16. Pointer (`src/input/pointer/mod.rs`, `grab.rs`, `cursor_image.rs`)

### 16.1 Event structs
- `MotionEvent { pub location: Point<f64, Logical>, pub serial: Serial, pub time: u32 }` (`:934-941`)
- `RelativeMotionEvent { pub delta: Point<f64, Logical>, pub delta_unaccel: Point<f64, Logical>, pub utime: u64 }` (`:945-952`)
- `ButtonEvent { pub serial: Serial, pub time: u32, pub button: u32, pub state: ButtonState }` (`:959-973`, `Copy`)
- `AxisFrame { pub source: Option<AxisSource>, pub relative_direction: (AxisRelativeDirection, AxisRelativeDirection), pub time: u32, pub axis: (f64, f64), pub v120: Option<(i32, i32)>, pub stop: (bool, bool) }` (`:988-1004`, `#[must_use]`, `Copy`). Builder (`:1094-1179`): `AxisFrame::new(time: u32)`, `.source(AxisSource)`, `.relative_direction(Axis, AxisRelativeDirection)`, `.v120(Axis, steps: i32)`, `.value(Axis, f64)` (adds), `.stop(Axis)`.
- Gesture events `GestureSwipeBeginEvent { serial, time, fingers: u32 }`, `GestureSwipeUpdateEvent { time, delta }`, `GestureSwipeEndEvent { serial, time, cancelled }`, `GesturePinchBeginEvent`, `GesturePinchUpdateEvent { time, delta, scale: f64, rotation: f64 }`, `GesturePinchEndEvent`, `GestureHoldBeginEvent`, `GestureHoldEndEvent` (`:1008-1092`).
- `enum Focus { Keep, Clear }` (`:925-930`) — for `set_grab`.
- `enum CursorImageStatus { Hidden, Named(CursorIcon), Surface(WlSurface) }` (`cursor_image.rs:33-43`), `CursorImageStatus::default_named()` = `Named(CursorIcon::Default)` (`:47`). `CursorImageSurfaceData = Mutex<CursorImageAttributes { hotspot: Point<i32, Logical> }>` (`:10-29`) stored in the cursor surface's `data_map`.

### 16.2 `PointerHandle<D>` (`:146-496`, `Clone + Eq + Hash`)
```rust
pub fn set_grab<G: PointerGrab<D> + 'static>(&self, data: &mut D, grab: G, serial: Serial, focus: Focus)  // :168
pub fn unset_grab(&self, data: &mut D, serial: Serial, time: u32)  // :178 (restores pending focus)
pub fn has_grab(&self, serial: Serial) -> bool   // :187      pub fn is_grabbed(&self) -> bool  // :196
pub fn grab_start_data(&self) -> Option<GrabStartData<D>>  // :202
pub fn with_grab<T>(&self, f: impl FnOnce(Serial, &dyn PointerGrab<D>) -> T) -> Option<T>  // :211
pub fn motion(&self, data: &mut D, focus: Option<(D::PointerFocus, Point<f64, Logical>)>, event: &MotionEvent)  // :232
pub fn relative_motion(&self, data: &mut D, focus: Option<(D::PointerFocus, Point<f64, Logical>)>, event: &RelativeMotionEvent)  // :252
pub fn button(&self, data: &mut D, event: &ButtonEvent)   // :271
pub fn axis(&self, data: &mut D, details: AxisFrame)      // :291
pub fn frame(&self, data: &mut D)                         // :305   (send after every motion/button/axis batch)
pub fn gesture_swipe_begin/update/end, gesture_pinch_begin/update/end, gesture_hold_begin/end(&self, data, &Event)  // :321-441
pub fn current_location(&self) -> Point<f64, Logical>     // :444
pub fn set_location(&self, location: Point<f64, Logical>) // :464
pub fn last_enter(&self) -> Option<Serial>                // :472 (wayland_frontend)
pub fn current_focus(&self) -> Option<D::PointerFocus>    // :493 (requires PointerFocus: Clone)
```
`motion`'s `focus` tuple is `(target, target_origin_in_global_coords)`; internally the target receives `event.location - loc` (`:785-799`). Passing `None` leaves the current focus and resets the cursor to `default_named()` via `data.cursor_image` (`:814-817`).

### 16.3 `PointerTarget<D>` (`:98-144`) and `PointerGrab<D>` (`grab.rs:37-173`)
`PointerTarget<D>: IsAlive + PartialEq + Clone + Debug + Send` requires `enter`, `motion`, `relative_motion`, `button`, `axis`, `frame`, all 8 gesture methods, `leave(&self, seat, data, serial: Serial, time: u32)`; default `replace(..)` (`:133-143`).
`PointerGrab<D>: Send + Downcast` requires `motion(&mut self, data, handle: &mut PointerInnerHandle<'_, D>, focus: Option<(D::PointerFocus, Point<f64, Logical>)>, event: &MotionEvent)`, `relative_motion(..)`, `button(&mut self, data, handle, event: &ButtonEvent)`, `axis(&mut self, data, handle, details: AxisFrame)`, `frame(&mut self, data, handle)`, the 8 gesture methods, `start_data(&self) -> &GrabStartData<D>`, `unset(&mut self, data: &mut D)`.
`GrabStartData<D> { pub focus: Option<(D::PointerFocus, Point<f64, Logical>)>, pub button: u32, pub location: Point<f64, Logical> }` (`grab.rs:178-187`).
`PointerInnerHandle` (`:500-700`): `set_grab(&mut self, handler: &mut dyn PointerGrab<D>, data, serial, focus: Focus, grab: G)` (`:518`), `unset_grab(&mut self, handler, data, serial, time, restore_focus: bool)` (`:534`), `current_focus()` (`:548`), `current_location()` (`:553`), `current_pressed(&self) -> &[u32]` (`:561`), plus `motion/relative_motion/button/axis/frame/gesture_*` forwarding to the focused target (`:576-699`).
Built-in: `DefaultGrab` sets a `ClickGrab` on button press (`grab.rs:233-250`) that keeps focus on the pressed surface until all buttons are released (`:377-383`). The full move/resize grab implementations are in `smallvil/src/grabs/move_grab.rs` and `resize_grab.rs` (copy verbatim; every gesture method just forwards to `handle.gesture_*`, and `button` calls `handle.unset_grab(self, data, event.serial, event.time, true)` when `!handle.current_pressed().contains(&BTN_LEFT)`).

### 16.4 Pointer processing for libinput (anvil `input_handler.rs`)
Relative motion (`on_pointer_move`, `:832-950`, constraints elided):
```rust
let mut pointer_location = self.pointer.current_location();
let serial = SCOUNTER.next_serial();
let pointer = self.pointer.clone();
let under = self.surface_under(pointer_location);
pointer.relative_motion(self, under.clone(), &RelativeMotionEvent { delta: evt.delta(), delta_unaccel: evt.delta_unaccel(), utime: evt.time() });
pointer_location += evt.delta();
pointer_location = self.clamp_coords(pointer_location);   // clamp to union of output geometries (:1219-1247)
let new_under = self.surface_under(pointer_location);      // (note anvil passes `under`, computed before the move)
pointer.motion(self, under, &MotionEvent { location: pointer_location, serial, time: evt.time_msec() });
pointer.frame(self);
```
Absolute motion (`on_pointer_move_absolute`, `:952-985`): `max_x = sum of output widths; max_y = tallest output height; pointer_location = (evt.x_transformed(max_x), evt.y_transformed(max_y)).into(); clamp; motion(...); frame`.
smallvil single-output absolute (`smallvil/src/input.rs:254-277`): `let pos = event.position_transformed(output_geo.size) + output_geo.loc.to_f64();`.
Button (`on_pointer_button`, `:224-243`): on `Pressed` first `update_keyboard_focus(location, serial)` (raise + `keyboard.set_focus`), then `pointer.button(self, &ButtonEvent { button: evt.button_code(), state: evt.state(), serial, time: evt.time_msec() }); pointer.frame(self);`. smallvil version (`input.rs:278-322`) also calls `space.raise_element(&window, true)` and `send_pending_configure()` on all windows so the Activated state propagates.
Axis (`on_pointer_axis`, `:401-437`):
```rust
let horizontal_amount = evt.amount(Axis::Horizontal).unwrap_or_else(|| evt.amount_v120(Axis::Horizontal).unwrap_or(0.0) * 15.0 / 120.);
let vertical_amount   = evt.amount(Axis::Vertical).unwrap_or_else(|| evt.amount_v120(Axis::Vertical).unwrap_or(0.0) * 15.0 / 120.);
let horizontal_amount_discrete = evt.amount_v120(Axis::Horizontal);
let vertical_amount_discrete = evt.amount_v120(Axis::Vertical);
let mut frame = AxisFrame::new(evt.time_msec()).source(evt.source());
if horizontal_amount != 0.0 {
    frame = frame.relative_direction(Axis::Horizontal, evt.relative_direction(Axis::Horizontal));
    frame = frame.value(Axis::Horizontal, horizontal_amount);
    if let Some(discrete) = horizontal_amount_discrete { frame = frame.v120(Axis::Horizontal, discrete as i32); }
}
if vertical_amount != 0.0 { /* same for Vertical */ }
if evt.source() == AxisSource::Finger {
    if evt.amount(Axis::Horizontal) == Some(0.0) { frame = frame.stop(Axis::Horizontal); }
    if evt.amount(Axis::Vertical) == Some(0.0) { frame = frame.stop(Axis::Vertical); }
}
let pointer = self.pointer.clone();
pointer.axis(self, frame);
pointer.frame(self);
```
`surface_under` (smallvil `state.rs:204-210`): `self.space.element_under(pos).and_then(|(window, location)| window.surface_under(pos - location.to_f64(), WindowSurfaceType::ALL).map(|(s, p)| (s, (p + location).to_f64())))`.

---

## 17. Desktop: `Space`, `SpaceElement`, `Window`, `PopupManager`, utils

### 17.1 `Space<E: SpaceElement>` (`src/desktop/space/mod.rs:51-474`; `Default` at `:73`; methods need `E: SpaceElement + PartialEq`)
- `map_element<P: Into<Point<i32, Logical>>>(&mut self, element: E, location: P, activate: bool)` (`:102`) — re-mapping moves; `activate` sets `set_activate(true)` on it and false on all others.
- `raise_element(&mut self, element: &E, activate: bool)` (`:128`)
- `unmap_elem(&mut self, element: &E)` (`:151`) — note the name is `unmap_elem`, there is no `unmap_elements` in 0.7.
- `elements(&self) -> impl DoubleEndedIterator<Item = &E> + ExactSizeIterator` (`:161`, back-to-front z order)
- `elements_for_output<'o>(&'o self, output: &'o Output) -> impl DoubleEndedIterator<Item = &'o E>` (`:166`)
- `element_under<P: Into<Point<f64, Logical>>>(&self, point: P) -> Option<(&E, Point<i32, Logical>)>` (`:185`) — returns element and its render location (= mapped location minus `geometry().loc`).
- `output_under<P>(&self, point: P) -> impl Iterator<Item = &Output>` (`:203`)
- `element_location(&self, &E) -> Option<Point<i32, Logical>>` (`:227`), `element_bbox` (`:235`), `element_geometry` (`:245`)
- `map_output<P: Into<Point<i32, Logical>>>(&mut self, output: &Output, location: P)` (`:258`), `outputs(&self) -> impl Iterator<Item = &Output>` (`:268`), `unmap_output(&mut self, &Output)` (`:275`)
- `output_geometry(&self, o: &Output) -> Option<Rectangle<i32, Logical>>` (`:288`) — uses `current_mode`, `current_transform`, `current_scale().fractional_scale()`.
- `outputs_for_element(&self, elem: &E) -> Vec<Output>` (`:308`)
- `refresh(&mut self)` (`:330`) — drops dead elements, sends `output_enter/leave`, calls `E::refresh`, `output.cleanup()`. Call once per frame.
- `render_elements_for_region<'a, R: Renderer, S: Into<Scale<f64>>>(&'a self, renderer: &mut R, region: &Rectangle<i32, Logical>, scale: S, alpha: f32) -> Vec<<E as AsRenderElements<R>>::RenderElement> where R::TextureId: Texture + 'static, E: AsRenderElements<R>` (`:381-392`)
- `render_elements_for_output<'a, R: Renderer + ImportAll>(&'a self, renderer: &mut R, output: &Output, alpha: f32) -> Result<Vec<SpaceRenderElements<R, E::RenderElement>>, OutputError> where R::TextureId: Clone + Texture + 'static, E: AsRenderElements<R>, SpaceRenderElements<..>: From<Wrap<E::RenderElement>>` (`:418-434`) — includes layer surfaces.
- Free fn `space_render_elements<'a, R: Renderer + ImportAll, E: SpaceElement + PartialEq + AsRenderElements<R> + 'a, S: IntoIterator<Item = &'a Space<E>>>(renderer: &mut R, spaces: S, output: &Output, alpha: f32) -> Result<Vec<SpaceRenderElements<R, E::RenderElement>>, OutputNoMode> where R::TextureId: Clone + Texture + 'static` (`:578-595`).
- Free fn `render_output<'a, 'd, R: Renderer + ImportAll, C: RenderElement<R>, E, S>(output: &Output, renderer: &mut R, framebuffer: &mut R::Framebuffer<'_>, alpha: f32, age: usize, spaces: S, custom_elements: &'a [C], damage_tracker: &'d mut OutputDamageTracker, clear_color: impl Into<Color32F>) -> Result<RenderOutputResult<'d>, OutputDamageTrackerError<R::Error>>` (`:667-691`) — convenience for non-DRM-compositor paths.
- `SpaceRenderElements<R, E>` is generated by `render_elements!` (`:515-526`): variants `Surface(WaylandSurfaceRenderElement<R>)`, `Element(Wrap<E>)`, requires `R: ImportAll`. For the DRM path you typically feed `space_render_elements(..)` output (plus cursor elements) to `DrmCompositor::render_frame`.

**Renderer bounds implied for a custom Vulkan renderer**: `Window: AsRenderElements<R>` requires `R: Renderer + ImportAll, R::TextureId: Clone + 'static` (`src/desktop/space/wayland/window.rs:87-91`); `WaylandSurfaceRenderElement<R>` requires `R: Renderer + ImportAll` for `Element`/`RenderElement` impls (`src/backend/renderer/element/surface.rs:285`, `:371-373`) and `render_elements_from_surface_tree<R, E>(renderer, surface, location: Point<i32, Physical>, scale, alpha, kind: Kind)` (`:90-99`) needs `R: Renderer + ImportAll`. So the Vulkan renderer must implement `ImportAll` (= `ImportMem` for shm + `ImportDma` for dma-bufs) in addition to `Renderer`.

### 17.2 `SpaceElement` (`src/desktop/space/element/mod.rs:54-81`)
```rust
pub trait SpaceElement: IsAlive {
    fn geometry(&self) -> Rectangle<i32, Logical> { self.bbox() }
    fn bbox(&self) -> Rectangle<i32, Logical>;                          // required
    fn is_in_input_region(&self, point: &Point<f64, Logical>) -> bool;  // required
    fn z_index(&self) -> u8 { RenderZindex::Overlay as u8 }
    fn set_activate(&self, activated: bool);                            // required
    fn output_enter(&self, output: &Output, overlap: Rectangle<i32, Logical>);  // required
    fn output_leave(&self, output: &Output);                            // required
    fn refresh(&self) {}
}
```
`RenderZindex { Background = 10, Bottom = 20, Shell = 30, Top = 40, Overlay = 60 }` (`:26-37`). The `space_elements!` macro (`:467-484`) builds an enum implementing `SpaceElement + IsAlive` over several element types.

### 17.3 `Window` (`src/desktop/wayland/window.rs`)
- `Window::new_wayland_window(toplevel: ToplevelSurface) -> Window` (`:114`) (`Window::new` is `#[deprecated]`, `:108`). `Clone + Eq + Hash`, `IsAlive` (`:75`).
- `is_wayland()` (`:142`), `geometry() -> Rectangle<i32, Logical>` (`:154`, xdg geometry clamped to bbox), `bbox()` (`:174`), `bbox_with_popups()` (`:186`)
- `set_activated(&self, active: bool) -> bool` (`:200`) — sets/unsets `xdg_toplevel::State::Activated` in the pending state; you still must `send_pending_configure()`.
- `send_frame<T, F>(&self, output: &Output, time: T, throttle: Option<Duration>, primary_scan_out_output: F) where T: Into<Duration>, F: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy` (`:224-233`) — covers popups too.
- `send_dmabuf_feedback<'a, P, F>(&self, output: &Output, primary_scan_out_output: P, select_dmabuf_feedback: F) where P: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy, F: Fn(&WlSurface, &SurfaceData) -> &'a DmabufFeedback + Copy` (`:247-255`)
- `take_presentation_feedback<F1, F2>(&self, output_feedback: &mut OutputPresentationFeedback, primary_scan_out_output: F1, presentation_feedback_flags: F2) where F1: FnMut(&WlSurface, &SurfaceData) -> Option<Output> + Copy, F2: FnMut(&WlSurface, &SurfaceData) -> wp_presentation_feedback::Kind + Copy` (`:278-286`)
- `with_surfaces<F>(&self, processor: F) where F: FnMut(&WlSurface, &SurfaceData)` (`:307`)
- `on_commit(&self)` (`:324`) — recomputes bbox; call from `CompositorHandler::commit` for the root surface.
- `surface_under<P: Into<Point<f64, Logical>>>(&self, point: P, surface_type: WindowSurfaceType) -> Option<(WlSurface, Point<i32, Logical>)>` (`:336`) — point relative to the window's render location; checks popups first.
- `toplevel(&self) -> Option<&ToplevelSurface>` (`:363`), `underlying_surface(&self) -> &WindowSurface` (`:382`, `enum WindowSurface { Wayland(ToplevelSurface), X11(..) }` `:32-38`), `override_z_index(&self, u8)` (`:387`), `user_data(&self) -> &UserDataMap` (`:393`).
- `bitflags WindowSurfaceType: u32 { TOPLEVEL = 1, SUBSURFACE = 2, POPUP = 4, ALL }` (`:86-102`).
- `impl SpaceElement for Window` (`space/wayland/window.rs:17-85`): `bbox = bbox_with_popups`, `is_in_input_region = surface_under(.., ALL).is_some()`, `z_index` from the atomic, `set_activate = set_activated`, `output_enter/leave/refresh` call `output_update` which sends `wl_surface.enter/leave` for the whole tree.

### 17.4 Popups (`src/desktop/wayland/popup/`)
- `enum PopupKind { Xdg(xdg::PopupSurface), InputMethod(input_method::PopupSurface) }` (`mod.rs:19-24`), `wl_surface(&self) -> &WlSurface` (`:46`), `geometry(&self) -> Rectangle<i32, Logical>` (`:61`); `From<xdg::PopupSurface>` (`:105`).
- `PopupManager` (`manager.rs:19-213`, `Default`): `track_popup(&mut self, kind: PopupKind) -> Result<(), DeadResource>` (`:27`), `commit(&mut self, surface: &WlSurface)` (`:38`), `grab_popup<D>(&mut self, root: D::KeyboardFocus, popup: PopupKind, seat: &Seat<D>, serial: Serial) -> Result<PopupGrab<D>, PopupGrabError> where D: SeatHandler + 'static, D::KeyboardFocus: WaylandFocus + From<PopupKind>, D::PointerFocus: From<D::KeyboardFocus> + WaylandFocus` (`:58-69`), `find_popup(&self, &WlSurface) -> Option<PopupKind>` (`:162`), `PopupManager::popups_for_surface(surface: &WlSurface) -> impl Iterator<Item = (PopupKind, Point<i32, Logical>)>` (`:177`, assoc fn), `PopupManager::dismiss_popup(surface: &WlSurface, popup: &PopupKind) -> Result<(), DeadResource>` (`:189`), `cleanup(&mut self)` (`:205`, call per frame).
- `find_popup_root_surface(popup: &PopupKind) -> Result<WlSurface, DeadResource>` (`:219`), `get_popup_toplevel_coords(popup: &PopupKind) -> Point<i32, Logical>` (`:242`).
- `PopupKeyboardGrab::new(&grab)`, `PopupPointerGrab::new(&grab)`, `PopupUngrabStrategy::All`, `PopupGrab::{current_grab, previous_serial, serial, ungrab}` (used in anvil `shell/xdg.rs:397-443`).

### 17.5 Desktop utils (`src/desktop/wayland/utils.rs`, re-exported as `smithay::desktop::utils`)
- `bbox_from_surface_tree<P: Into<Point<i32, Logical>>>(surface: &WlSurface, location: P) -> Rectangle<i32, Logical>` (`:57`)
- `under_from_surface_tree<P>(surface, point: Point<f64, Logical>, location: P, surface_type: WindowSurfaceType) -> Option<(WlSurface, Point<i32, Logical>)>` (`:94`)
- `with_surfaces_surface_tree<F: FnMut(&WlSurface, &SurfaceData)>(surface, processor: F)` (`:153`)
- `surface_primary_scanout_output(_surface: &WlSurface, states: &SurfaceData) -> Option<Output>` (`:169`) — pass this fn item as the `primary_scan_out_output` argument everywhere.
- `update_surface_primary_scanout_output<F>(surface: &WlSurface, output: &Output, surface_data: &SurfaceData, states: &RenderElementStates, compare: F) -> Option<Output> where F: for<'a> Fn(&'a Output, &'a RenderElementState, &'a Output, &'a RenderElementState) -> &'a Output` (`:185-193`) — use `smithay::backend::renderer::element::default_primary_scanout_output_compare`; call after each render with the `RenderElementStates` from the frame (anvil `state.rs:996-1037` `update_primary_scanout_output`).
- `send_frames_surface_tree<T: Into<Duration>, F: FnMut(&WlSurface, &SurfaceData) -> Option<Output>>(surface, output, time: T, throttle: Option<Duration>, primary_scan_out_output: F)` (`:217-226`) — sends `wl_callback.done(time.as_millis())` only if the surface's primary scanout output is `output`, or if `throttle` elapsed (occluded surfaces).
- `send_dmabuf_feedback_surface_tree<'a, P, F>(surface, output, primary_scan_out_output: P, select_dmabuf_feedback: F) where F: Fn(&WlSurface, &SurfaceData) -> &'a DmabufFeedback` (`:274-282`)
- `OutputPresentationFeedback::new(output: &Output)` (`:377`), `output()` (`:387`), `presented<T, Kind>(&mut self, time: T, refresh: Refresh, seq: u64, flags: wp_presentation_feedback::Kind) where T: Into<Time<Kind>>, Kind: NonNegativeClockSource` (`:395-404`), `discarded(&mut self)` (`:417`).
- `take_presentation_feedback_surface_tree<F1, F2>(surface, output_feedback: &mut OutputPresentationFeedback, primary_scan_out_output: F1, presentation_feedback_flags: F2)` (`:431-439`)
- `surface_presentation_feedback_flags_from_states(surface: &WlSurface, states: &RenderElementStates) -> wp_presentation_feedback::Kind` (`:467`) — returns `Kind::ZeroCopy` when the element was scanned out directly.
- `SurfacePresentationFeedback` (`:309-364`), `SurfaceFrameThrottlingState` internal.

### 17.6 Per-frame reference sequence (anvil `state.rs:642-980`, simplified for a single Space, no layers)
```rust
// after DrmCompositor::render_frame(...) returned `render_frame_result` with `.states: RenderElementStates`
update_primary_scanout_output(&space, &output, &dnd_icon, &cursor_status, &render_frame_result.states); // update_surface_primary_scanout_output per surface
let feedback = take_presentation_feedback(&output, &space, &render_frame_result.states);              // OutputPresentationFeedback
// ... queue_frame / on vblank:
feedback.presented(clock_time, Refresh::fixed(refresh_duration), seq, wp_presentation_feedback::Kind::Vsync | HwClock | HwCompletion);
// post_repaint:
for window in space.elements() {
    if space.outputs_for_element(window).contains(&output) {
        window.send_frame(&output, time, Some(Duration::from_secs(1)), surface_primary_scanout_output);
        window.send_dmabuf_feedback(&output, surface_primary_scanout_output, |surface, _| select_dmabuf_feedback(surface, &states, &render_feedback, &scanout_feedback));
    }
}
space.refresh(); popups.cleanup(); display_handle.flush_clients();
```

---

## 18. End-to-end `State` sketch for skarn (all handler impls + delegates + loop integration)

```rust
use std::sync::Arc;
use smithay::{
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_drm_syncobj, delegate_fractional_scale,
    delegate_output, delegate_presentation, delegate_seat, delegate_shm, delegate_viewporter,
    delegate_xdg_decoration, delegate_xdg_shell,
    backend::{allocator::dmabuf::Dmabuf, drm::DrmDeviceFd, input::{Event, InputBackend, InputEvent, KeyState, KeyboardKeyEvent, PointerButtonEvent, PointerMotionEvent, PointerAxisEvent, AbsolutePositionEvent, Axis, AxisSource},
              renderer::utils::on_commit_buffer_handler},
    desktop::{find_popup_root_surface, get_popup_toplevel_coords, PopupKind, PopupManager, Space, Window, WindowSurfaceType},
    input::{keyboard::{FilterResult, Keysym, KeysymHandle, ModifiersState, XkbConfig}, pointer::{AxisFrame, ButtonEvent, CursorImageStatus, Focus, MotionEvent, PointerHandle, RelativeMotionEvent}, Seat, SeatHandler, SeatState},
    output::Output,
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction},
        wayland_protocols::xdg::{decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode, shell::server::xdg_toplevel},
        wayland_server::{backend::{ClientData, ClientId, DisconnectReason}, protocol::{wl_buffer::WlBuffer, wl_seat, wl_surface::WlSurface}, Client, Display, DisplayHandle, Resource},
    },
    utils::{Clock, Logical, Monotonic, Point, Serial, SERIAL_COUNTER},
    wayland::{
        buffer::BufferHandler,
        compositor::{get_parent, is_sync_subsurface, with_states, CompositorClientState, CompositorHandler, CompositorState},
        dmabuf::{DmabufFeedback, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        drm_syncobj::{DrmSyncobjHandler, DrmSyncobjState},
        fractional_scale::{with_fractional_scale, FractionalScaleHandler, FractionalScaleManagerState},
        output::{OutputHandler, OutputManagerState},
        presentation::PresentationState,
        seat::WaylandFocus,
        selection::{data_device::{set_data_device_focus, ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler}, SelectionHandler},
        shell::xdg::{decoration::{XdgDecorationHandler, XdgDecorationState}, PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData},
        shm::{ShmHandler, ShmState},
        socket::ListeningSocketSource,
        viewporter::ViewporterState,
    },
};

#[derive(Default)]
pub struct ClientState { pub compositor_state: CompositorClientState }
impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

pub struct Skarn {
    pub display_handle: DisplayHandle,
    pub handle: LoopHandle<'static, Skarn>,
    pub loop_signal: LoopSignal,
    pub clock: Clock<Monotonic>,
    pub space: Space<Window>,
    pub popups: PopupManager,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub dmabuf_global: DmabufGlobal,
    pub drm_syncobj_state: Option<DrmSyncobjState>,
    pub output_manager_state: OutputManagerState,
    pub seat_state: SeatState<Skarn>,
    pub data_device_state: DataDeviceState,
    pub presentation_state: PresentationState,
    pub fractional_scale_state: FractionalScaleManagerState,
    pub viewporter_state: ViewporterState,
    pub seat: Seat<Skarn>,
    pub pointer: PointerHandle<Skarn>,
    pub cursor_status: CursorImageStatus,
    pub suppressed_keys: Vec<Keysym>,
    // backend: Vulkan renderer, DrmDevice, DrmCompositor, Output, feedback (render_feedback, scanout_feedback), ...
}

impl Skarn {
    pub fn new(event_loop: &mut EventLoop<'static, Skarn>, display: Display<Skarn>, drm_fd: DrmDeviceFd,
               dmabuf_default_feedback: DmabufFeedback) -> Self {
        let dh = display.handle();
        let handle = event_loop.handle();
        let source = ListeningSocketSource::new_auto().unwrap();
        std::env::set_var("WAYLAND_DISPLAY", source.socket_name());
        handle.insert_source(source, |client_stream, _, state| {
            let _ = state.display_handle.insert_client(client_stream, Arc::new(ClientState::default()));
        }).unwrap();
        handle.insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, state| {
            unsafe { display.get_mut().dispatch_clients(state).unwrap(); }   // Safety: display is never dropped here
            Ok(PostAction::Continue)
        }).unwrap();

        let clock = Clock::<Monotonic>::new();
        let compositor_state = CompositorState::new::<Self>(&dh);
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, vec![]);
        let mut dmabuf_state = DmabufState::new();
        let dmabuf_global = dmabuf_state.create_global_with_default_feedback::<Self>(&dh, &dmabuf_default_feedback);
        let drm_syncobj_state = smithay::wayland::drm_syncobj::supports_syncobj_eventfd(&drm_fd)
            .then(|| DrmSyncobjState::new::<Self>(&dh, drm_fd.clone()));
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let mut seat_state = SeatState::new();
        let data_device_state = DataDeviceState::new::<Self>(&dh);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let fractional_scale_state = FractionalScaleManagerState::new::<Self>(&dh);
        let viewporter_state = ViewporterState::new::<Self>(&dh);
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        seat.add_keyboard(XkbConfig::default(), 200, 25).expect("keyboard");
        let pointer = seat.add_pointer();
        Self { display_handle: dh, handle, loop_signal: event_loop.get_signal(), clock, space: Space::default(),
               popups: PopupManager::default(), compositor_state, xdg_shell_state, xdg_decoration_state, shm_state,
               dmabuf_state, dmabuf_global, drm_syncobj_state, output_manager_state, seat_state, data_device_state,
               presentation_state, fractional_scale_state, viewporter_state, seat, pointer,
               cursor_status: CursorImageStatus::default_named(), suppressed_keys: Vec::new() }
    }

    pub fn surface_under(&self, pos: Point<f64, Logical>) -> Option<(WlSurface, Point<f64, Logical>)> {
        self.space.element_under(pos).and_then(|(window, location)| {
            window.surface_under(pos - location.to_f64(), WindowSurfaceType::ALL)
                  .map(|(s, p)| (s, (p + location).to_f64()))
        })
    }

    pub fn process_input_event<I: InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::Keyboard { event } => {
                let serial = SERIAL_COUNTER.next_serial();
                let time = Event::time_msec(&event);
                let keyboard = self.seat.get_keyboard().unwrap();
                let key_state = event.state();
                let mut suppressed = std::mem::take(&mut self.suppressed_keys);
                let quit = keyboard.input::<bool, _>(self, event.key_code(), key_state, serial, time,
                    |_, mods: &ModifiersState, handle: KeysymHandle<'_>| {
                        let sym = handle.raw_latin_sym_or_raw_current_sym().unwrap_or_else(|| handle.modified_sym());
                        match key_state {
                            KeyState::Pressed if mods.logo && mods.shift && sym == Keysym::e => { suppressed.push(sym); FilterResult::Intercept(true) }
                            KeyState::Pressed => FilterResult::Forward,
                            KeyState::Released if suppressed.contains(&sym) => { suppressed.retain(|k| *k != sym); FilterResult::Intercept(false) }
                            KeyState::Released => FilterResult::Forward,
                        }
                    });
                self.suppressed_keys = suppressed;
                if quit == Some(true) { self.loop_signal.stop(); }
            }
            InputEvent::PointerMotion { event } => {
                let serial = SERIAL_COUNTER.next_serial();
                let pointer = self.pointer.clone();
                let mut location = pointer.current_location();
                let under = self.surface_under(location);
                pointer.relative_motion(self, under.clone(), &RelativeMotionEvent { delta: event.delta(), delta_unaccel: event.delta_unaccel(), utime: event.time() });
                location += event.delta();
                let location = self.clamp_to_outputs(location);           // clamp against space.output_geometry()
                let under = self.surface_under(location);
                pointer.motion(self, under, &MotionEvent { location, serial, time: event.time_msec() });
                pointer.frame(self);
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let output = self.space.outputs().next().unwrap();
                let output_geo = self.space.output_geometry(output).unwrap();
                let location = event.position_transformed(output_geo.size) + output_geo.loc.to_f64();
                let serial = SERIAL_COUNTER.next_serial();
                let pointer = self.pointer.clone();
                let under = self.surface_under(location);
                pointer.motion(self, under, &MotionEvent { location, serial, time: event.time_msec() });
                pointer.frame(self);
            }
            InputEvent::PointerButton { event } => {
                let pointer = self.pointer.clone();
                let keyboard = self.seat.get_keyboard().unwrap();
                let serial = SERIAL_COUNTER.next_serial();
                let button = event.button_code();
                let state = event.state();
                if state == smithay::backend::input::ButtonState::Pressed && !pointer.is_grabbed() {
                    if let Some((window, _)) = self.space.element_under(pointer.current_location()).map(|(w, l)| (w.clone(), l)) {
                        self.space.raise_element(&window, true);
                        keyboard.set_focus(self, Some(window.toplevel().unwrap().wl_surface().clone()), serial);
                        self.space.elements().for_each(|w| { w.toplevel().unwrap().send_pending_configure(); });
                    } else {
                        self.space.elements().for_each(|w| { w.set_activated(false); w.toplevel().unwrap().send_pending_configure(); });
                        keyboard.set_focus(self, Option::<WlSurface>::None, serial);
                    }
                }
                pointer.button(self, &ButtonEvent { button, state, serial, time: event.time_msec() });
                pointer.frame(self);
            }
            InputEvent::PointerAxis { event } => { /* exactly the AxisFrame code of §16.4 */ }
            _ => {}
        }
    }
}

// ---- compositor / shm / buffer ----
impl CompositorHandler for Skarn {
    fn compositor_state(&mut self) -> &mut CompositorState { &mut self.compositor_state }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState { &client.get_data::<ClientState>().unwrap().compositor_state }
    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) { root = parent; }
            if let Some(window) = self.space.elements().find(|w| w.toplevel().unwrap().wl_surface() == &root) { window.on_commit(); }
        }
        // initial configure for toplevels
        if let Some(window) = self.space.elements().find(|w| w.toplevel().unwrap().wl_surface() == surface).cloned() {
            let sent = with_states(surface, |s| s.data_map.get::<XdgToplevelSurfaceData>().unwrap().lock().unwrap().initial_configure_sent);
            if !sent { window.toplevel().unwrap().send_configure(); }
        }
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(xdg)) = self.popups.find_popup(surface) {
            if !xdg.is_initial_configure_sent() { let _ = xdg.send_configure(); }
        }
    }
}
impl BufferHandler for Skarn { fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {} }
impl ShmHandler for Skarn { fn shm_state(&self) -> &ShmState { &self.shm_state } }
delegate_compositor!(Skarn);
delegate_shm!(Skarn);

// ---- xdg shell + decoration (force SSD) ----
impl XdgShellHandler for Skarn {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState { &mut self.xdg_shell_state }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        surface.with_pending_state(|s| { s.decoration_mode = Some(DecorationMode::ServerSide); });
        let window = Window::new_wayland_window(surface);
        self.space.map_element(window, (0, 0), true);
    }
    fn new_popup(&mut self, surface: PopupSurface, _positioner: PositionerState) {
        // unconstrain: see smallvil handlers/xdg_shell.rs:192-217
        let _ = self.popups.track_popup(PopupKind::Xdg(surface));
    }
    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|s| { s.geometry = positioner.get_geometry(); s.positioner = positioner; });
        surface.send_repositioned(token);
    }
    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}
    fn move_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial) { /* smallvil MoveSurfaceGrab */ }
    fn resize_request(&mut self, surface: ToplevelSurface, seat: wl_seat::WlSeat, serial: Serial, edges: xdg_toplevel::ResizeEdge) { /* smallvil ResizeSurfaceGrab */ }
}
delegate_xdg_shell!(Skarn);

impl XdgDecorationHandler for Skarn {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| { s.decoration_mode = Some(DecorationMode::ServerSide); });
        if toplevel.is_initial_configure_sent() { toplevel.send_pending_configure(); }
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {   // ignore the client's wish
        toplevel.with_pending_state(|s| { s.decoration_mode = Some(DecorationMode::ServerSide); });
        if toplevel.is_initial_configure_sent() { toplevel.send_pending_configure(); }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) { self.request_mode(toplevel, DecorationMode::ServerSide); }
}
delegate_xdg_decoration!(Skarn);

// ---- dmabuf / syncobj ----
impl DmabufHandler for Skarn {
    fn dmabuf_state(&mut self) -> &mut DmabufState { &mut self.dmabuf_state }
    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, dmabuf: Dmabuf, notifier: ImportNotifier) {
        // try importing into the Vulkan renderer (ImportDma::import_dmabuf); on success:
        if self.vk_import_ok(&dmabuf) { let _ = notifier.successful::<Skarn>(); } else { notifier.failed(); }
    }
}
delegate_dmabuf!(Skarn);
impl DrmSyncobjHandler for Skarn { fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> { self.drm_syncobj_state.as_mut() } }
delegate_drm_syncobj!(Skarn);

// ---- seat / selection ----
impl SeatHandler for Skarn {
    type KeyboardFocus = WlSurface; type PointerFocus = WlSurface; type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Skarn> { &mut self.seat_state }
    fn cursor_image(&mut self, _seat: &Seat<Self>, image: CursorImageStatus) { self.cursor_status = image; }
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let dh = &self.display_handle;
        let client = focused.and_then(|s| dh.get_client(s.id()).ok());
        set_data_device_focus(dh, seat, client);
    }
}
delegate_seat!(Skarn);
impl SelectionHandler for Skarn { type SelectionUserData = (); }
impl DataDeviceHandler for Skarn { fn data_device_state(&self) -> &DataDeviceState { &self.data_device_state } }
impl ClientDndGrabHandler for Skarn {}
impl ServerDndGrabHandler for Skarn {}
delegate_data_device!(Skarn);

// ---- output / presentation / fractional scale / viewporter ----
impl OutputHandler for Skarn {}
delegate_output!(Skarn);
delegate_presentation!(Skarn);
impl FractionalScaleHandler for Skarn {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        if let Some(output) = self.space.outputs().next().cloned() {
            with_states(&surface, |states| with_fractional_scale(states, |fs| fs.set_preferred_scale(output.current_scale().fractional_scale())));
        }
    }
}
delegate_fractional_scale!(Skarn);
delegate_viewporter!(Skarn);
```
Main: `let mut event_loop: EventLoop<'static, Skarn> = EventLoop::try_new()?; let display: Display<Skarn> = Display::new()?; let mut state = Skarn::new(&mut event_loop, display, ...); /* insert libinput + drm sources */ event_loop.run(None, &mut state, |_| {})?;` — `run` returns when `loop_signal.stop()` was called (calloop `loop_logic.rs:657-672`).

Output setup (smallvil `winit.rs:31-44`): `let output = Output::new("DP-1".into(), PhysicalProperties { size, subpixel: Subpixel::Unknown, make, model }); let _global = output.create_global::<Skarn>(&dh); output.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into())); output.set_preferred(mode); state.space.map_output(&output, (0, 0));`.

---

## 19. Serial / time helpers
- `smithay::utils::SERIAL_COUNTER: SerialCounter` (`utils/serial.rs:6`); `SerialCounter::next_serial(&self) -> Serial` (`:90`); `Serial(u32)` `Copy`, wrap-around aware `PartialOrd` (`:22-37`), `is_no_older_than(&self, other) -> bool` (`:56`), `From<u32>`/`Into<u32>` (`:39-51`).
- `Clock::<Monotonic>::new()`, `now() -> Time<Monotonic>`, `id() -> ClockId` (`utils/clock.rs:40-50`); `Time::as_millis() -> u32` (`:73`), `as_micros() -> u64` (`:86`); `impl<Kind: NonNegativeClockSource> From<Time<Kind>> for Duration` (`utils/clock.rs:103`) and the reverse (`:150`), so `clock.now()` can be passed wherever `impl Into<Duration>` / `T: Into<Duration>` is required (`Window::send_frame`, `PresentationFeedbackCallback::presented`).

---

## Critic corrections and additions

Spot-checked line-by-line against `scratchpad/smithay-0.7` (Cargo.toml `version = "0.7.0"`) and the dependency sources actually resolved by Skarn's `Cargo.lock` (`calloop 0.14.4`, `wayland-server 0.31.14`, `wayland-backend 0.3.17`, `wayland-protocols 0.32.13`, `xkbcommon 0.8.0`, `xkeysym 0.2.1`, `input 0.9.1`, `smithay 0.7.0`). Skarn's smithay feature set (`Cargo.toml:10-19`): `backend_drm, backend_gbm, backend_libinput, backend_udev, backend_session_libseat, backend_vulkan, desktop, wayland_frontend` — everything in this map is gated only on `wayland_frontend`/`desktop`/`backend_libinput`, so all of it is available.

### Errors found

**E1 — §6 and §18 "force server-side decorations": `send_pending_configure()` can silently send nothing.**
`ToplevelSurface::send_pending_configure` (`src/wayland/shell/xdg/mod.rs:1474-1480`) only calls `send_configure()` when `has_pending_changes()` (`:1722-1733`) is true, and that is `!initial_configure_sent || server_pending != current_server_state()` (`:285-287`). If `new_toplevel` already put `decoration_mode = Some(ServerSide)` into the pending state (as the §18 sketch does), then re-setting the same value in `new_decoration` / `request_mode` / `unset_mode` produces **no pending change**, so `send_pending_configure()` returns `None` and no `zxdg_toplevel_decoration_v1.configure` is emitted. Two consequences:
- a client that creates the decoration object *after* the initial xdg configure never receives the decoration configure (the decoration configure is only emitted from `send_configure`, `:1544-1554`, when `!initial_decoration_configure_sent || mode changed`, and `initial_decoration_configure_sent` is only set to true when a decoration object exists at the time of `send_configure`, `:1532-1534`);
- the protocol requires the compositor to answer every `set_mode`/`unset_mode` with a configure; `send_pending_configure` does not guarantee that.
The common ordering (client creates the decoration object before its first commit) still works with the sketch because `handle_commit` calls the unconditional `send_configure()` (`smallvil/src/handlers/xdg_shell.rs:170-172`), which sends both the xdg configure and the decoration configure. Corrected recipe (use the unconditional `send_configure()` once the initial configure has gone out):
```rust
impl XdgDecorationHandler for Skarn {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() { toplevel.send_configure(); }   // NOT send_pending_configure
    }
    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() { toplevel.send_configure(); }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() { toplevel.send_configure(); }
    }
}
```
(`send_configure` is safe to call repeatedly: it pushes a new `ToplevelConfigure` with a fresh serial, `:1525-1531`, and only emits the decoration event when needed.) The dispatch path that calls these handlers: `GetToplevelDecoration` → `new_decoration` (`decoration.rs:241-260`), `SetMode` → `request_mode` (`:290-292`), `UnsetMode` → `unset_mode` (`:296-297`); `Destroy` clears the stored decoration object (`:300-302`). The `delegate_xdg_decoration!` macro additionally dispatches `ZxdgToplevelDecorationV1` with user data `ToplevelSurface` (`decoration.rs:184-186`), and the manager `Dispatch` impl requires `D: XdgShellHandler + XdgDecorationHandler` (`:221-227`).

**E2 — §0/§1.5/§16.4 smallvil `state.rs` line numbers are wrong** (content is correct). Actual: constructors `smallvil/src/state.rs:53-77` (not 112-130); `init_wayland_listener` `:103-143` (not 162-202); `surface_under` `:145-151` (not 204-210); `ClientState` + `impl ClientData` `:154-162` (not 213-221); `Smallvil::new(event_loop: &mut EventLoop<CalloopData>, display: Display<Self>)` `:48`.

**E3 — §16.4 anvil `input_handler.rs` line numbers drift**: `on_pointer_move` starts at `:780` (not 832), `on_pointer_move_absolute` at `:884` (not 952), `clamp_coords` at `:1247` (not 1219). `on_pointer_button :224`, `on_pointer_axis :401`, `keyboard_key_to_action :137`, `process_input_event(&mut self, dh: &DisplayHandle, event: InputEvent<B>) :575` are correct. Note also that anvil really does pass the **pre-move** `under` to `pointer.motion` (`:785`, `:855-863`); the §18 sketch's recomputation after `location += delta` is the correct behaviour for a fresh compositor.

**E4 — §7.2** `ImportNotifier::successful` is `pub fn successful<D>(mut self)` (`dmabuf/mod.rs:881`); `incomplete/invalid_dimensions/invalid_format/failed` are all `(mut self)` (`:928-957`). Cosmetic.

**E5 — §11** `SelectionHandler` has supertraits: `pub trait SelectionHandler: Sized + SeatHandler` (`selection/mod.rs:31`). The report omitted `SeatHandler`.

**E6 — §12 wlr_layer** `WlrLayerShellHandler` (`shell/wlr_layer/mod.rs:266-291`) has two more optional methods the report left out: `fn new_popup(&mut self, parent: LayerSurface, popup: xdg::PopupSurface) {}` and `fn ack_configure(&mut self, surface: WlSurface, configure: LayerSurfaceConfigure) {}`. Required are `shell_state` and `new_layer_surface(&mut self, surface: LayerSurface, output: Option<WlOutput>, layer: Layer, namespace: String)`.

**E7 — §12 anvil line ref**: `PresentationState::new::<Self>(&dh, clock.id() as u32)` is at `anvil/src/state.rs:635` (not 559). `Clock::id()` returns `rustix::time::ClockId` (`utils/clock.rs:1`, `:50`), a `#[repr(i32)]` enum, so the `as u32` cast is valid.

### Omissions filled

**O1 — `Space::new` does not exist** (assignment asked for it). Construct with `Space::<Window>::default()` (`space/mod.rs:73`). `unmap_elem` (`:151`) is the only unmap; there is no `unmap_elements` (report already correct on this).

**O2 — `Refresh` constructors** (§12/§17.6 used `Refresh::fixed`): `Refresh::variable(min: impl Into<Duration>) -> Self` (`presentation/mod.rs:216`), `Refresh::fixed(rate: impl Into<Duration>) -> Self` (`:221`). anvil vblank flags: `Kind::Vsync | Kind::HwClock | Kind::HwCompletion` (`anvil/src/udev.rs:1232-1234`), `feedback.presented(clock, Refresh::fixed(frame_duration), seq as u64, flags)` (`:1278`).

**O3 — `ClientData` bound**: `pub trait ClientData: downcast_rs::DowncastSync` (`wayland-backend-0.3.17/src/server_api.rs:110`), i.e. the `ClientState` struct must be `Send + Sync + 'static` (`CompositorClientState` is, smallvil compiles with exactly this struct). `wayland_server::backend` is `pub mod backend` re-exporting wayland-backend's server API (`wayland-server-0.31.14/src/lib.rs:101`); `smithay::reexports` (`src/reexports.rs`) exposes `calloop, drm, gbm, input, rustix, udev, wayland_protocols, wayland_protocols_misc, wayland_protocols_wlr, wayland_server, ash, ...` but NOT `wayland_backend` — import `ClientData/ClientId/DisconnectReason` via `smithay::reexports::wayland_server::backend::{...}` as smallvil does (`smallvil/src/state.rs:9`).

**O4 — Space error types** for `render_elements_for_output`/`space_render_elements`: `pub enum OutputError { NoMode(#[from] OutputNoMode), Unmapped }` (`space/mod.rs:478-484`); `space_render_elements` returns `Result<_, OutputNoMode>` (`:590`). `Space::element_under` returns the element's *render location* = `mapped location - element.geometry().loc` (`:509-511`), which is exactly what `Window::surface_under` expects as origin (`window.rs:336-360`, popups checked first, then toplevel tree).

**O5 — `XdgShellState::new` default capabilities** verified: `Fullscreen, Maximize, Minimize, WindowMenu` (`xdg/mod.rs:1229-1242`). `PopupConfigureError { AlreadyConfigured, NotReactive }` (`:1758-1767`).

**O6 — `PointerTarget::replace` default** (`pointer/mod.rs:133-143`) does `leave(old)`, then `data.cursor_image(seat, CursorImageStatus::default_named())`, then `enter(new)`; and `PointerInner::motion` with `focus == None` sends `leave` to the old target and resets the cursor (`:814-817`). So a `SeatHandler::cursor_image` impl will see `Named(CursorIcon::Default)` every time the pointer leaves a surface — store it and render accordingly. `smithay::input::pointer` re-exports `CursorIcon` (from `cursor-icon`), `CursorImageAttributes`, `CursorImageStatus`, `CursorImageSurfaceData`, `ClickGrab`, `GrabStartData`, `PointerGrab` (`pointer/mod.rs:16-21`).

**O7 — Handle trait impls**: `KeyboardHandle<D>` has manual `Clone` (`keyboard/mod.rs:650`) and `PartialEq` (`:659`); `PointerHandle<D>` has `Clone` (`pointer/mod.rs:65`), `Hash` (`:81`), `PartialEq` (`:88`), `Eq` (`:95`). `Seat`, `SeatHandler`, `SeatState` are defined directly in `src/input/mod.rs` (`SeatHandler :146-164`), with submodules `pub mod keyboard; pub mod pointer; pub mod touch;` (`:140-142`).

**O8 — Modifier derivation** (§15.3): `ModifiersState::update_with` (`modifiers_state.rs:39-50`) uses `MOD_NAME_CTRL/ALT/SHIFT/CAPS/LOGO/NUM/ISO_LEVEL3_SHIFT` and `MOD_NAME_MOD3` for `iso_level5_shift`, all with `STATE_MODS_EFFECTIVE` — so `mods.shift` is true for a held Shift *and* for latched/locked shift; `caps_lock` is independent of `shift`.

**O9 — Keysym/keysyms constants** verified in the resolved crates: `xkeysym-0.2.1/src/automatically_generated.rs:5958` `pub const E: Keysym` (= `0x45`, `:805`), `:6024` `pub const e: Keysym` (= `0x65`, `:871`), `:9736` `XF86_Switch_VT_1` (= `0x1008fe01`); `Keysym::key_char` (`lib.rs:181`), `Keysym::raw` (`:126`). `xkbcommon-0.8.0/src/xkb/keysyms.rs:678` `KEY_E = 0x0045`, `:744` `KEY_e = 0x0065`, `:4511` `KEY_XF86Switch_VT_1 = 0x1008_FE01`, `:638` `KEY_1`; `xkb/mod.rs:61` `pub use xkeysym::KeyCode as Keycode;`, `:89` `pub use xkeysym::Keysym;`. anvil imports them as `smithay::input::keyboard::{keysyms as xkb, FilterResult, Keysym, ModifiersState}` (`anvil/src/input_handler.rs:17`), hence `xkb::KEY_XF86Switch_VT_1` in `process_keyboard_shortcut`.

**O10 — Event-loop flush placement**: anvil's udev run loop is `while running { event_loop.dispatch(Some(16ms), &mut state)?; state.space.refresh(); state.popups.cleanup(); display_handle.flush_clients().unwrap(); }` (`anvil/src/udev.rs:523-532`). If you use `event_loop.run(None, &mut state, cb)` instead, put `space.refresh(); popups.cleanup(); display_handle.flush_clients()` in `cb` (calloop calls `cb(data)` after every dispatch, `calloop-0.14.4/src/loop_logic.rs:667-671`), otherwise replies queued during dispatch are only flushed at the next render.

**O11 — Popup grab bounds** (§17.4): `PopupManager::grab_popup` requires `D::KeyboardFocus: WaylandFocus + From<PopupKind>` and `D::PointerFocus: From<D::KeyboardFocus> + WaylandFocus` (`popup/manager.rs:58-70`). With `KeyboardFocus = PointerFocus = WlSurface` these `From` impls do not exist, so popup grabs need a focus enum like anvil's `KeyboardFocusTarget`/`PointerFocusTarget` (`anvil/src/focus.rs:35,53`, `From<PopupKind> :503,540`, `From<KeyboardFocusTarget> for PointerFocusTarget :547`). For the minimal compositor leave `XdgShellHandler::grab` empty as smallvil does.

**O12 — `TrancheFlags::Scanout`** confirmed in use: `anvil/src/udev.rs:736` passes `Some(zwp_linux_dmabuf_feedback_v1::TrancheFlags::Scanout)` to `add_preference_tranche`. `Format` in `DmabufFeedbackBuilder::new/add_preference_tranche` is `smithay::backend::allocator::Format` (`dmabuf/mod.rs:217-220`).

### Verified OK (checked line-by-line against source)
- `CompositorHandler` trait and required/optional split (`compositor/mod.rs:557-603`); `CompositorState::new` bound (`:680-685`); `with_states :399`, `get_parent :372`, `is_sync_subsurface :382`, `add_blocker :552`, `add_pre_commit_hook :452-455`, `add_destruction_hook :507-510`; `Blocker`/`BlockerState` (`transaction.rs:54-67`); `CompositorClientState::blocker_cleared :633`; `delegate_compositor :728`; `on_commit_buffer_handler<D: 'static>(surface)` (`renderer/utils/wayland.rs:369`).
- `XdgShellHandler` — all 23 methods, exactly 5 required (`xdg/mod.rs:1090-1213`); `XdgShellState::new :1229`; `ToplevelSurface` methods `:1415-1750`; `PopupSurface` methods `:1791-2118`; `PositionerState` fields (`:491-504`), `get_geometry :638`, `get_unconstrained_geometry :691`; `ToplevelState` fields (`:863-877`); `SurfaceCachedState :1059-1064`; `Configure :2136-2143`; `XdgToplevelSurfaceData = Mutex<XdgToplevelSurfaceRoleAttributes> :392`; `delegate_xdg_shell :2161-2183`.
- `XdgDecorationState::new` bound (`decoration.rs:117-126`), `XdgDecorationHandler` three required methods (`:158-167`), `delegate_xdg_decoration :173`.
- `DmabufHandler` (`dmabuf/mod.rs:992-1018`), `ImportNotifier::successful` bound (`:881-887`), `#[must_use]` (`:852`), `DmabufFeedbackBuilder::new :315`, `add_preference_tranche(self, target_device: dev_t, flags: Option<TrancheFlags>, formats) :341-346`, `build :390`, `DmabufState::new :588`, `create_global_with_default_feedback :645`, `set_default_feedback :751`, `get_dmabuf :1029`, `delegate_dmabuf :1037` (dispatches `ZwpLinuxDmabufV1`, `ZwpLinuxBufferParamsV1`, `WlBuffer: Dmabuf`, `ZwpLinuxDmabufFeedbackV1`); `select_dmabuf_feedback` (`element/utils/wayland.rs:11-16`); `default_primary_scanout_output_compare` (`element/mod.rs:270-275`).
- `supports_syncobj_eventfd(&DrmDeviceFd) -> bool` (`drm_syncobj/mod.rs:69`), `DrmSyncobjHandler::drm_syncobj_state -> Option<&mut DrmSyncobjState>` (`:80-82`), `DrmSyncobjState::new<D>(display, import_device: DrmDeviceFd)` (`:132-137`), `DrmSyncobjCachedState :91-95`, dispatch bounds `:280-285`, `generate_blocker` (`sync_point.rs:176`), `delegate_drm_syncobj :500`.
- `OutputHandler::output_bound` default (`output/mod.rs:112-115`), `OutputManagerState::new_with_xdg_output :126-131`, `Output::create_global :201-206` (v4), `delegate_output :332`; `src/output.rs` method lines `258-413`.
- `SeatHandler` (`input/mod.rs:146-164`), `Seat::add_keyboard(xkb_config, repeat_delay: i32, repeat_rate: i32) -> Result<KeyboardHandle<D>, KeyboardError>` (`:561-566`, `KeyboardError = keyboard::Error :131`), `add_pointer :429`, `get_pointer :446`, `get_keyboard :583`; `new_wl_seat` bounds incl. `PointerFocus: WaylandFocus, KeyboardFocus: WaylandFocus` (`wayland/seat/mod.rs:167-172`), `WaylandFocus` (`:98-120`), `Dispatch<WlSeat>` requires `D: CompositorHandler` (`:257`), `delegate_seat :229`.
- `KeysymHandle::{xkb, modified_sym, modified_syms, raw_syms, raw_latin_sym_or_raw_current_sym, raw_code}` (`keyboard/mod.rs:399-475`) and their semantics (`modified_sym` = `key_get_one_sym`; `raw_syms` = level-0 syms of current layout; latin fallback scans other layouts for ascii non-control).
- `KeyboardHandle::input<T, F>(&self, data, keycode: Keycode, state: KeyState, serial: Serial, time: u32, filter: F) -> Option<T> where F: FnOnce(&mut D, &ModifiersState, KeysymHandle<'_>) -> FilterResult<T>` (`:948-959`); `input_intercept :978`, `input_forward :1013`, `set_focus :1052`; `FilterResult { Forward, Intercept(T) }` (`:549-555`); `KeyboardTarget` (`:36-70`); `KeyboardGrab` (`:594-625`); `ModifiersState` fields (`modifiers_state.rs:9-35`), `SerializedMods :120-130`; `XkbConfig` fields (`xkb_config.rs:12-30`, `Default`).
- `PointerHandle::{set_grab :168, unset_grab :178, has_grab :187, is_grabbed :196, grab_start_data :202, motion :232, relative_motion :252, button :271, axis :291, frame :305, current_location :444, set_location :464, current_focus :493}`; `MotionEvent/RelativeMotionEvent/ButtonEvent/AxisFrame` fields (`pointer/mod.rs:934-1004`); `AxisFrame::{new :1096, source :1114, relative_direction :1120, v120 :1137, value :1152, stop :1168}`; `Focus :925`; `CursorImageStatus`/`default_named` (`cursor_image.rs`); `PointerTarget` (`:98-144`); `PointerGrab` (`grab.rs:37-173`); `GrabStartData { focus, button, location }` (`grab.rs:178-187`); `PointerInnerHandle::{set_grab :518, unset_grab :534, current_focus :548, current_location :553, current_pressed :561}`; `DefaultGrab` → `ClickGrab` (`grab.rs:233-250`, released when `current_pressed().is_empty()` `:377-383`).
- Input backend: `Keycode` re-export (`backend/input/mod.rs:5`), `Device :20-37`, `DeviceCapability :42-50`, `Event::{time_msec, time, device} :53-69`, `KeyState :92-97`, `KeyboardKeyEvent :100-114`, `MouseButton :133-144`, `ButtonState :148-153`, `PointerButtonEvent :156-191`, `Axis :320`, `AxisSource :329`, `AxisRelativeDirection :362`, `PointerAxisEvent :381-397`, `PointerMotionEvent :418-440`, `PointerMotionAbsoluteEvent :461`, `AbsolutePositionEvent :465-500`, `InputBackend :627`, `InputEvent :683-820`; libinput backend (`libinput/mod.rs:39, 583, 676-679, 707-711`); session `Event { PauseSession, ActivateSession }` (`session/mod.rs:63-69`); anvil libinput setup (`udev.rs:286-313`).
- `ShmState::new` bound (`shm/mod.rs:142-160`, mandatory Argb8888/Xrgb8888, v2), `ShmHandler :184-187`, `delegate_shm :504`; `BufferHandler::buffer_destroyed` (`buffer/mod.rs:18-23`).
- `DataDeviceHandler/ClientDndGrabHandler/ServerDndGrabHandler` (`data_device/mod.rs:114-192`), `DataDeviceState::new :202-206` (v3), `set_data_device_focus :244-247`, `delegate_data_device :506`.
- `PresentationState::new<D>(display, clk_id: u32)` bound (`presentation/mod.rs:97-104`, v2), `Refresh :202-212`, `PresentationFeedbackCallback::presented :233`, `delegate_presentation :351`; `FractionalScaleManagerState::new` bound + `D: FractionalScaleHandler` (`fractional_scale/mod.rs:82-89`), `FractionalScaleHandler::new_fractional_scale` default (`:213-216`), `set_preferred_scale :238`, `with_fractional_scale :254`, `delegate_fractional_scale :268`; `ViewporterState::new` bound (`viewporter/mod.rs:81-86`), `Dispatch<WpViewport>` requires `CompositorHandler` (`:196`), `delegate_viewporter :433`.
- `ListeningSocketSource::{new_auto :65, with_name :80, socket_name :90}`, `EventSource` assoc types (`socket.rs:100-103`).
- `Space` methods (`space/mod.rs:102, 128, 151, 161, 166, 185, 203, 227, 235, 245, 258, 268, 275, 288, 308, 330, 381, 418, 578, 667`) and their bounds; `SpaceRenderElements` via `render_elements!` (`:515-526`); `SpaceElement` (`element/mod.rs:54-81`), `RenderZindex :26-37`.
- `Window::{new_wayland_window :114, geometry :154, bbox :174, set_activated :200, send_frame :224-233, send_dmabuf_feedback :247-255, take_presentation_feedback :278-286, with_surfaces :307, on_commit :324, surface_under :336, toplevel :363, underlying_surface :382, user_data :393}`, `WindowSurfaceType` bits (`:86-102`), `Window: Clone + PartialEq + Eq + Hash + IsAlive` (`:55-84`), `WaylandFocus for Window :398-407`; `impl SpaceElement for Window` (`space/wayland/window.rs:17-85`), `AsRenderElements` bound `R: Renderer + ImportAll, R::TextureId: Clone + 'static` (`:87-91`); `WaylandSurfaceRenderElement` bounds (`element/surface.rs:285`, `:371-375`), `render_elements_from_surface_tree` (`:90-101`).
- `PopupManager::{track_popup :27, commit :38, grab_popup :58, find_popup :162, popups_for_surface :177, dismiss_popup :189, cleanup :205}`, `find_popup_root_surface :219`, `get_popup_toplevel_coords :242`; `PopupKind :19`, `From<xdg::PopupSurface> :105`.
- Desktop utils (`desktop/wayland/utils.rs`, re-exported as `smithay::desktop::utils`, `desktop/mod.rs:56-60`): `bbox_from_surface_tree :57`, `under_from_surface_tree :94`, `with_surfaces_surface_tree :153`, `surface_primary_scanout_output :169`, `update_surface_primary_scanout_output :185-193`, `send_frames_surface_tree :217-226`, `send_dmabuf_feedback_surface_tree :274-282`, `OutputPresentationFeedback::{new :377, output :387, presented :395-404, discarded :417}`, `take_presentation_feedback_surface_tree :431-439`, `surface_presentation_feedback_flags_from_states :467`.
- All 45 `delegate_*!` macros and their file:line locations (`grep -rn "macro_rules! delegate_" src/` = 45 hits, identical to §13); invocation grammar `($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty)`.
- `SERIAL_COUNTER` (`utils/serial.rs:6`), `next_serial :90`, `Serial` `PartialOrd :22`, `is_no_older_than :56`; `Clock::{new :40, now :45, id :50}`, `Time::{as_millis :73, as_micros :86}`, `From<Time<Kind>> for Duration :103`.
- wayland-server 0.31.14 `display.rs` (`new :43, handle :50, dispatch_clients :58, flush_clients :63, AsFd :73, insert_client :105, get_client :115, create_global :126, DisplayHandle::flush_clients :205`), `client.rs:31 get_data`; wayland-backend 0.3.17 `ClientData` (`server_api.rs:110-122`), `DisconnectReason` (`types/server.rs:58-63`); calloop 0.14.4 (`insert_source :101, try_new :408, handle :434, dispatch :627, get_signal :641, run :657, LoopSignal::stop :838, wakeup :848`; `Generic::new :189`, `NoIoDrop::get_mut :122`, `EventSource for Generic` assoc types `:271-273`).
- smallvil handler impls (`handlers/mod.rs`, `handlers/compositor.rs`, `handlers/xdg_shell.rs`, `input.rs`, `winit.rs`, `grabs/*.rs`) quoted in §0, §2.5, §5.6, §10.4, §11, §16.4 match the source verbatim (only the `state.rs` line numbers were off, see E2). anvil `process_keyboard_shortcut` (`input_handler.rs:1297-1320`), `KeyAction::Quit → running.store(false)` (`:69-72`), suppressed-keys logic (`:180-207`), `XdgDecorationHandler` (`state.rs:438-471`), `FractionalScaleHandler` (`:474-522`), `update_primary_scanout_output` (`:1020-1037`), `new_surface` pre-commit blocker hook (`shell/mod.rs:117-171`), popup `grab` (`shell/xdg.rs:397-443`), `ack_configure` SSD toggle (`:250-263`) all match.
- §15.8 Super+Shift+E analysis is correct: with Shift held, `modified_sym()` = `Keysym::E` (0x45), `raw_syms()` = `[Keysym::e]`, `raw_latin_sym_or_raw_current_sym()` = `Some(Keysym::e)` (0x65); the filter runs after `key_input` updated `mods_state` (`keyboard/mod.rs:991-1000`), `Intercept(v)` → `input()` returns `Some(v)` and nothing is forwarded (`:960-965`), `Forward` → `input_forward` records the key and delivers `key` (+`modifiers` if changed) via the grab (`:1013-1043`).
