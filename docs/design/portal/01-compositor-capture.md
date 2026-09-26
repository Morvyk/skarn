# 01 — Compositor-side capture in Skarn

Subsystem owner: compositor capture (ext-foreign-toplevel-list-v1, ext-image-capture-source-v1,
ext-image-copy-capture-v1, the workspace source, live thumbnails for the picker, and the renderer
changes they need).

Everything below was checked against the working tree at `aed6d3f` (Smithay 0.7.0,
wayland-server 0.31.14, wayland-protocols 0.32.13, calloop 0.14.4). The generated
ext-image-copy-capture / ext-image-capture-source server bindings were compile-checked in a
scratch crate (`scratchpad/design/scratch-capture`): every request/event/enum name used in this
document exists as written.

---

## 0. Summary of decisions

1. **Smithay 0.7 has no image-capture modules** (only `wayland::foreign_toplevel_list`). Skarn
   implements ext-image-capture-source-v1 and ext-image-copy-capture-v1 itself on top of the
   server bindings in `smithay::reexports::wayland_protocols::ext::{image_capture_source,
   image_copy_capture}::v1::server` (Smithay enables the `staging` + `server` features). Not a
   blocker.
2. **New module `src/capture/`** (protocol layer generic over a `CaptureHandler` trait so it can be
   tested in-process without a GPU, plus Skarn-specific rendering).
3. **Captures are rendered, never copied from the swapchain.** The output's own framebuffer is
   wrong whenever something is on a plane (cursor plane, overlay planes, direct scanout of a
   fullscreen window) and it is PQ/FP16 on HDR outputs. Every capture re-renders the source's
   element list with the renderer's output colour set to `OutputColorState::SDR`, so captures are
   always **8-bit sRGB SDR** (SDR content bit-exact, HDR content converted by the existing
   clip-at-reference-white path).
4. **Zero copy for dma-buf:** a capture session renders straight into the client's dma-buf
   (`Bind<Dmabuf>`, cached per `WeakDmabuf`). shm is the compatibility path (render into a
   compositor texture, asynchronous GPU→host readback, `memcpy` of the stale region only).
5. **Buffers are always upright:** output captures are rendered in the output's logical
   orientation at its native (mode) resolution; the `transform` event is always `normal`.
6. **Per-session damage tracking = "probe + painter"**: two Smithay `OutputDamageTracker`s per
   session. The *probe* (`damage_output(1, ..)`, no GPU) decides whether the source has new
   content and yields the exact frame-to-frame damage that is reported; the *painter*
   (`render_output(age 1, ..)`) draws, with an invisible `DamageInjector` element that forces the
   regions a recycled buffer missed (our own per-buffer history) plus the client's
   `damage_buffer` rectangles to be redrawn.
7. **Scheduling:** output sources are captured in a hook at the end of `Skarn::render_surface`
   (`src/backend/surface.rs:844`), i.e. exactly when the output itself repaints (the existing
   invariant "every visual change requests a repaint of its output" gives complete trigger
   coverage) and after the DRM frame is already queued (never delays the flip). Toplevel and
   workspace sources, cursor sessions and toplevel thumbnails are handled in a **capture pass**
   run once per main-loop iteration (`src/backend/mod.rs:264`). GPU completion is observed by
   putting the render's exported `sync_file` in calloop; `ready` is sent only after it signalled
   (NVIDIA has no implicit dma-buf sync).
8. **Window capture = client area only**: the window's geometry (`Window::geometry()`, CSD
   shadows excluded) with its popups, **without** Skarn's titlebar/border and without the rounded
   corner clip, at the fractional scale of the output the window is mostly shown on. Size changes
   are debounced (200 ms settle / 1 s max); in between the content is scaled-to-fit (letterboxed)
   into the old buffer size so PipeWire does not renegotiate on every resize step.
9. **Workspace ("all monitors") source**: bounding box of all outputs in the global logical
   layout, at the largest output scale (clamped so no side exceeds 8192 px), gaps filled opaque
   black. Composed from per-output **mirrors** (persistent SDR textures at native resolution) so
   each output shows exactly its own content (no double-drawn windows that span outputs, no
   content in the gaps). Minted only through `skarn_portal_v1` via
   `capture::init_source(data_init, new_id, CaptureSource::Workspace)`.
10. **Cursors:** `paint_cursors` composites the pointer (SDR, at the capture scale) when it is over
    the source. **Cursor sessions (`create_pointer_cursor_session`) are implemented** — that is how
    the portal supports ScreenCast `cursor_mode = Metadata` (position/hotspot events + cursor bitmap
    frames), which WebRTC and OBS use and which avoids re-rendering video frames when only the
    pointer moves. Worth it; scheduled after the core path (CAP-14).
11. **Live thumbnails for the compositor-drawn picker**: `CaptureState::thumbnail_create(spec)`
    returns a `ThumbnailId`; the picker draws `ThumbnailView::element(..)` (a
    `TextureRenderElement<VulkanTexture>` backed by a damage-tracked `TextureRenderBuffer`).
    Rendered at 2× the thumbnail size then box-downscaled 2:1 (cheap anti-aliasing without
    mipmaps), capped at `max_fps`. Compositor overlays (picker, dialogs) are **never** part of any
    capture or thumbnail.
12. **Renderer changes:** (a) growable frame-slot ring (today the 4th render in a row blocks the
    CPU on the GPU, `src/render/mod.rs:511`); (b) `Offscreen<VulkanTexture>` + `Bind<VulkanTexture>`
    (device-local optimal-tiling render targets that can be sampled); (c) asynchronous readback
    returning a `sync_file`.
13. **Security:** capture globals are visible to the portal always, to unsandboxed clients per
    `[capture] clients = "unsandboxed" | "portal"` (default **"unsandboxed"**), never to clients
    that connected through `wp_security_context_v1` (implemented as part of this work) and never
    to XWayland. ext-foreign-toplevel-list (a taskbar protocol) is visible to every unsandboxed
    client regardless of the capture policy.

No hard blocker was found in the decided architecture.

---

## 1. Scope

In scope: server side of ext-foreign-toplevel-list-v1 (via Smithay), ext-image-capture-source-v1
(output + foreign-toplevel managers, the workspace hook), ext-image-copy-capture-v1 (sessions,
frames, cursor sessions), capture rendering, scheduling, the thumbnail API for the picker,
renderer work, client roles/security context, the `[capture]` config table.

Out of scope (other designers): the portal daemon and PipeWire, `skarn_portal_v1` XML (I specify
the one request I need, §7.4), the picker/dialog UI (I provide thumbnails), portal spawning
(I specify the `ClientRole` it must set), Screenshot/RemoteDesktop.

---

## 2. What the code gives us today (integration points)

| Fact | Where |
|---|---|
| Only `Bind<Dmabuf>`; the framebuffer type `VulkanTarget` borrows a `&Dmabuf` | `src/render/mod.rs:708-744`, `src/render/texture.rs:228-262` |
| Frame ring of 3 slots; `prepare_slot` **blocks** on the slot's previous timeline value | `src/render/mod.rs:93`, `:302-327`, `:511-527`; slot picked round-robin in `src/render/frame.rs:226`, advanced at `:573` |
| Every frame begins with `housekeeping()` + `flush_uploads()` | `src/render/frame.rs:223-224` |
| Target acquire/release barriers assume a foreign-queue dma-buf | `src/render/frame.rs:244-305`, `:545-568` |
| `ExportMem` readback blocks in `map_texture` on the timeline | `src/render/export.rs:103-255`, `:319-338` |
| Render formats (fourcc × modifier, `COLOR_ATTACHMENT`) queried at start-up; LINEAR included on NVIDIA | `src/render/format.rs:105-176` (`FormatSupport::query`), `VulkanRenderer::render_formats()` `src/render/mod.rs:338` |
| `set_output_color` is renderer-global state, set before every output render | `src/render/mod.rs:346-358`, `src/backend/surface.rs:584` |
| Every element is wrapped in `ColorManaged` carrying its source description; conversion is decided at draw time against the renderer's output state | `src/backend/render_elements.rs:63-203` |
| The compositor pointer image is CPU-converted to the output encoding (PQ on HDR) and tagged passthrough → must not be reused for SDR captures | `src/backend/surface.rs:332-358`, `src/backend/render_elements.rs:295-360` |
| Element assembly for an output (fullscreen branch, layers, windows+decorations, rounded client clip) with scale read from the output inside | `src/backend/render_elements.rs:417-528` (scale at `:430`, `:461`) |
| Output render: pointer + dnd in `custom`, `output_elements`, `drm_output.render_frame`, `queue_frame` | `src/backend/surface.rs:570-692` |
| `render_surface` (called when a repaint is requested and no flip is pending) | `src/backend/surface.rs:844-998`; `render_frame` call `:907`; Ok arm `:911`, `post_repaint` `:916`; Err arm `:955` |
| Pointer motion requests a repaint of all outputs | `src/input.rs:308` |
| Main loop per-iteration refresh point | `src/backend/mod.rs:264-282` |
| Renderer + render node created per device | `src/backend/device.rs:185-187` |
| Output teardown | `src/backend/device.rs:560-605` |
| Client data (`ClientState` only holds compositor state); socket accept | `src/state.rs:97-101`, `:434-449`; XWayland uses `XWaylandClientData` (`:955-966`) |
| Commit handler (finds the window of a root surface) | `src/state.rs:1035-1105` |
| Window lookup incl. minimized and popups | `src/state.rs:575-596` |
| Title/app id helpers for both xdg and X11 | `src/window.rs:105-139` |
| Title refresh for xdg (`title_changed`) and X11 (`property_notify`) funnels into one function | `src/shell.rs:916`, `:1193`, `src/xwayland.rs:503-509` |
| Toplevel/X11 removal | `src/shell.rs:1208-1238`, `src/xwayland.rs:327-344` |
| Minimized windows leave the `Space`, are `Suspended` | `src/shell.rs:748-786`, `Skarn::minimized` |
| Smithay `Window` render elements include xdg popups | `smithay-0.7.0/src/desktop/space/wayland/window.rs:87-127` |
| `OutputDamageTracker::damage_output(age=1)` returns only new damage; when the (age-extended) damage is empty it returns early without touching its state; `render_output` skips rendering on empty damage | `smithay-0.7.0/src/backend/renderer/damage/mod.rs:355`, `:464-500`, `:690-730`, `:778` |
| `TextureRenderBuffer::render().draw(\|tex\| ..)` + `TextureRenderElement::from_texture_render_buffer` carry damage snapshots | `smithay-0.7.0/src/backend/renderer/element/texture.rs:277-466` |
| `&E` implements `Element`/`RenderElement` | `smithay-0.7.0/src/backend/renderer/element/mod.rs:420`, `:465` |
| `ForeignToplevelListState::new_with_filter`, `new_toplevel`, `ForeignToplevelHandle::{from_resource, identifier, send_title, send_app_id, send_done, send_closed, user_data}`, 32-char random identifiers | `smithay-0.7.0/src/wayland/foreign_toplevel_list/mod.rs` |
| `SecurityContextState::new(dh, filter)`, `SecurityContextHandler::context_created(source, context)` | `smithay-0.7.0/src/wayland/security_context/mod.rs:23-86` |

---

## 3. Architecture overview

```
 clients                          Skarn main thread
 ┌───────────────────────────┐    ┌──────────────────────────────────────────────────────────────────┐
 │ xdg-desktop-portal-skarn  │    │ capture::toplevels  ext_foreign_toplevel_list_v1 (Smithay)       │
 │  (ClientRole::Portal)     │───▶│ capture::source     ext_image_capture_source_v1 + 2 managers      │
 │ grim / wl-screenrec       │    │                     + init_source() hook for skarn_portal_v1      │
 │  (policy "unsandboxed")   │    │ capture::protocol   ext_image_copy_capture_{manager,session,      │
 └───────────────────────────┘    │                     frame,cursor_session}_v1  (generic, testable) │
                                  │        │ frame pending / constraints                              │
                                  │        ▼                                                          │
                                  │ capture::render                                                   │
                                  │   output hook  (end of render_surface, per output repaint)        │
                                  │   capture pass (end of every main-loop iteration)                 │
                                  │        │                                                          │
                                  │        ├─ ScenePipeline: probe + painter + DamageInjector         │
                                  │        ├─ SceneView: mirrors (workspace) / thumbnail views        │
                                  │        ▼                                                          │
                                  │ VulkanRenderer (output colour = SDR while capturing)              │
                                  │   Bind<Dmabuf> client buffer │ Offscreen texture + async readback  │
                                  │        │ sync_file                                                │
                                  │        ▼                                                          │
                                  │ calloop Generic(fd) ─▶ capture_gpu_done ─▶ shm memcpy ─▶ ready    │
                                  └──────────────────────────────────────────────────────────────────┘
```

---

## 4. Module layout

New files (compositor crate `skarn`, repository root):

| File | Contents | ≈ lines |
|---|---|---|
| `src/capture/mod.rs` | `CaptureState` (all capture state), public API, `Skarn::capture_refresh` (capture pass), dirty tracking, ids | 450 |
| `src/capture/policy.rs` | `CapturePolicy`, `PolicyCell` (`Arc<AtomicU8>`), `client_class(&Client)`, visibility predicates | 120 |
| `src/capture/toplevels.rs` | ext-foreign-toplevel-list integration: `ToplevelTracker`, `sync`, `ForeignToplevelListHandler` | 220 |
| `src/capture/source.rs` | `CaptureSource`, `CaptureSourceData`, both source managers, `init_source`, `create_source` | 200 |
| `src/capture/protocol.rs` | `CaptureHandler` trait, dispatch for manager/session/frame/cursor session, constraints sending, buffer validation, error posting, `delegate_capture!` | 600 |
| `src/capture/session.rs` | `Session`, `FrameRecord`, `FrameState`, `Constraints`, `CaptureBuffer`, `check_buffer` | 250 |
| `src/capture/geometry.rs` | pure maths: source sizes/scales, workspace layout, fit/letterbox, cursor position mapping, damage merging (unit-tested) | 250 |
| `src/capture/pipeline.rs` | `ScenePipeline`, `DamageHistory`, `DamageInjector`, `PaintElement<'a>` | 350 |
| `src/capture/scene.rs` | element builders: output scene, toplevel (+X11 companions), workspace composition, capture pointer | 300 |
| `src/capture/render.rs` | output hook, per-kind render functions, in-flight bookkeeping, fence watching, completion (`capture_gpu_done`), shm copy | 550 |
| `src/capture/views.rs` | `SceneView` (mirrors, thumbnail views), 2:1 downscale, thumbnails API, `SKARN_DEBUG_THUMBNAILS` | 400 |
| `src/capture/cursor.rs` | cursor sessions: enter/leave/position/hotspot, cursor image frames | 300 |
| `src/capture/tests.rs` | in-process protocol harness (wayland-client ↔ wayland-server over a socketpair) | 500 |
| `src/render/offscreen.rs` | optimal-tiling image creation for `Offscreen<VulkanTexture>` | 150 |
| `examples/capture-probe.rs` | dev tool: capture outputs/toplevels (shm or dma-buf via GBM), print events, write PNGs | 500 |

Changed files: `src/main.rs` (`mod capture;`), `src/state.rs` (ClientRole, `capture` and
`security_context_state` fields, delegates, commit hook), `src/shell.rs`, `src/xwayland.rs`
(toplevel-list dirty marks), `src/backend/render_elements.rs` (explicit scale), `src/backend/surface.rs`
(hook), `src/backend/mod.rs` (capture pass call), `src/backend/device.rs` (render device
registration, output removal), `src/config/mod.rs` + `config.example.toml` (`[capture]`),
`src/render/{mod,frame,texture,export,format,selftest}.rs`, `Cargo.toml` (dev-dependencies
`wayland-client = "0.31"`, `wayland-protocols = { version = "0.32.13", features = ["client", "staging"] }`,
`gbm = "0.18"` for the probe), `docs/ARCHITECTURE.md`, `README.md`.

---

## 5. Client roles, security context, policy

### 5.1 `ClientRole` (shared with the portal-spawning code)

```rust
// src/state.rs
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Who is at the other end of the connection (privileged protocols check this).
    pub role: ClientRole,
}

#[derive(Debug, Clone, Default)]
pub enum ClientRole {
    /// Connected to the listening socket.
    #[default]
    Regular,
    /// xdg-desktop-portal-skarn, spawned by Skarn over a pre-connected socket (WAYLAND_SOCKET).
    Portal,
    /// Connected through a `wp_security_context_v1` listener (Flatpak, ...).
    Sandboxed(smithay::wayland::security_context::SecurityContext),
}
```

`ClientState::default()` stays valid (socket accept at `src/state.rs:441` unchanged). The portal
spawner (other designer) inserts its client with `ClientRole::Portal`. XWayland keeps
`XWaylandClientData` and therefore has no role → treated as "denied" for every capture global.

### 5.2 wp_security_context_v1

Implement Smithay's `SecurityContextHandler` (anvil pattern):

```rust
impl SecurityContextHandler for Skarn {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        let inserted = self.handle.insert_source(source, move |stream, _, state| {
            let data = ClientState { role: ClientRole::Sandboxed(context.clone()), ..Default::default() };
            if let Err(err) = state.display_handle.insert_client(stream, Arc::new(data)) {
                warn!("failed to add sandboxed client: {err}");
            }
        });
        if let Err(err) = inserted { warn!("cannot listen on a security context: {}", err.error); }
    }
}
smithay::delegate_security_context!(Skarn);
// Skarn::new:
let security_context_state = SecurityContextState::new::<Skarn, _>(&dh, |client| {
    // Must exclude sandboxed clients (Smithay's doc: "It *must* exclude clients created through a security context").
    matches!(client.get_data::<ClientState>().map(|s| &s.role), Some(ClientRole::Regular | ClientRole::Portal))
});
```

Without this, Flatpak apps connect to the main socket and cannot be told apart from native ones.

### 5.3 Policy

```rust
// src/capture/policy.rs
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CapturePolicy { #[default] Unsandboxed, Portal }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientClass { Portal, Regular, Sandboxed, Denied /* XWayland, unknown data */ }

pub fn client_class(client: &Client) -> ClientClass;          // reads ClientState.role
pub struct PolicyCell(AtomicU8);                               // shared by all global filters
impl PolicyCell { pub fn get(&self) -> CapturePolicy; pub fn set(&self, p: CapturePolicy); }

/// Capture globals: ext_image_copy_capture_manager_v1, ext_output_image_capture_source_manager_v1,
/// ext_foreign_toplevel_image_capture_source_manager_v1.
pub fn may_capture(class: ClientClass, policy: CapturePolicy) -> bool {
    match class {
        ClientClass::Portal => true,
        ClientClass::Regular => policy == CapturePolicy::Unsandboxed,
        ClientClass::Sandboxed | ClientClass::Denied => false,
    }
}
/// ext_foreign_toplevel_list_v1 (a taskbar protocol: titles and app ids only).
pub fn may_list_toplevels(class: ClientClass) -> bool { matches!(class, ClientClass::Portal | ClientClass::Regular) }
```

Global data for our three capture globals: `CaptureGlobalData { policy: Arc<PolicyCell> }`;
`GlobalDispatch::can_view(client, data) = may_capture(client_class(&client), data.policy.get())`
(wayland-server refuses binds of globals a client cannot view). The toplevel list uses
`ForeignToplevelListState::new_with_filter::<Skarn>(&dh, |c| may_list_toplevels(client_class(c)))`.

Config (`src/config/mod.rs`, new table, `deny_unknown_fields` like the others):

```toml
[capture]
# Who may use the screen capture protocols (ext-image-copy-capture-v1 and the capture source
# managers) directly, without going through the portal and its picker:
#   "unsandboxed" (default)  every client that did not connect through a security context:
#                            grim, wl-screenrec, OBS's wlrobs, ...
#   "portal"                 only xdg-desktop-portal-skarn.
# Sandboxed clients (Flatpak) and X11 applications never see these protocols; the portal always does.
clients = "unsandboxed"
```

Live reload: `Skarn::apply_config` calls `self.capture.set_policy(config.capture.clients)`. New binds
follow the new policy at once; sessions owned by clients that lost access are stopped
(`stopped` + pending frame `failed(stopped)`), and `create_session` from their already-bound
managers yields an immediately-stopped session. Every first bind of a capture global by a
non-portal client is logged at `info` with the client's program name (audit trail; the program
name comes from `peer_pid`/`process_name`, `src/state.rs:104-116`, which should be stored in
`ClientState` too).

Rationale for the default: grim, wl-screenrec and OBS (wlrobs) are the tools users of a
wlroots-style compositor expect to work; an unsandboxed process can already read the user's
files and ptrace its siblings, and X11 clients can read each other's windows anyway. Users who
want GNOME-style "portal only" set `clients = "portal"`. Sandboxed apps are always forced
through the portal and its picker.

---

## 6. ext-foreign-toplevel-list-v1

Smithay's `ForeignToplevelListState` does all protocol work. Skarn decides *which windows*
are toplevels and keeps the handles in sync.

```rust
// src/capture/toplevels.rs
pub type ToplevelId = Arc<str>;          // the handle's identifier (32 random alphanumerics)

pub struct TrackedToplevel {
    pub window: Window,
    pub handle: ForeignToplevelHandle,
    pub title: String,
    pub app_id: String,
    pub last_scale: f64,                 // capture scale when last seen on an output (minimized windows)
}

pub struct ToplevelTracker {
    state: ForeignToplevelListState,
    by_id: HashMap<ToplevelId, TrackedToplevel>,
    order: Vec<ToplevelId>,             // creation order (for the picker fallback ordering)
    dirty: bool,
}

impl ToplevelTracker {
    pub fn mark_dirty(&mut self);
    pub fn contains(&self, window: &Window) -> bool;
    /// Reconcile with the compositor's windows. `windows` = space elements followed by minimized ones.
    pub fn sync<'a>(&mut self, windows: impl Iterator<Item = &'a Window>);
    pub fn get(&self, id: &str) -> Option<&TrackedToplevel>;
    pub fn find(&self, window: &Window) -> Option<(&ToplevelId, &TrackedToplevel)>;
    pub fn iter(&self) -> impl Iterator<Item = (&ToplevelId, &TrackedToplevel)>;
}
impl ForeignToplevelListHandler for Skarn { fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState { &mut self.capture.toplevels.state } }
smithay::delegate_foreign_toplevel_list!(Skarn);
```

A window is **listed** when all hold:

* it is alive and not an X11 override-redirect window (`window::is_override_redirect`, `src/window.rs:97`);
* xdg: its root surface has a committed buffer
  (`with_renderer_surface_state(surface, |s| s.buffer().is_some())`) — `new_toplevel` maps windows
  into the space before their first buffer (`src/shell.rs:1026-1049`), those must not appear yet;
* X11: it is in the space or in `Skarn::minimized` (i.e. managed and mapped).

Minimized windows stay listed (they are still toplevels). `sync`:

1. for listed windows without a handle: `state.new_toplevel::<Skarn>(title, app_id)` with
   `window::title`/`window::app_id` (`src/window.rs:105`, `:121`); insert;
2. for tracked windows: if title/app id changed, `send_title`/`send_app_id` then `send_done`
   (Smithay's setters already skip unchanged values, the `done` is ours);
3. tracked windows no longer listed or dead: `state.remove_toplevel(&handle)` (sends `closed`),
   remove from the map; every capture session/thumbnail on that `ToplevelId` is stopped (§15).

`sync` runs in the capture pass when `dirty`. Dirty marks (one-line calls
`self.capture.toplevels.mark_dirty()`):

* `CompositorHandler::commit` (`src/state.rs:1035`) when the root belongs to a window that is not
  yet tracked (`!self.capture.toplevels.contains(&window)`: a hash lookup keyed by the root surface id);
* `Skarn::refresh_window_title` (`src/shell.rs:916`) — covers xdg `title_changed` and X11 `Title`;
* `app_id_changed` (`src/shell.rs:1200`), X11 `property_notify` `Class` (`src/xwayland.rs:509`);
* `toplevel_destroyed` (`src/shell.rs:1208`), `remove_x11_window` (`src/xwayland.rs:327`),
  `map_window_request` (`src/xwayland.rs:374`).

The identifier is random per compositor run (Smithay), so it is only good for same-session
references (picker results, `skarn_portal_v1`); cross-restart restore of window sources is the
portal's job (match on app id + title from the list it binds).

---

## 7. ext-image-capture-source-v1

### 7.1 Source model

```rust
// src/capture/source.rs
#[derive(Clone, Debug)]
pub enum CaptureSource {
    Output(WeakOutput),                  // smithay::output::WeakOutput
    Toplevel(ToplevelId),
    /// Every output, composed in the global logical layout (skarn_portal_v1 only).
    Workspace,
    /// Created from an inert object (destroyed wl_output, closed toplevel handle).
    Invalid,
}
impl CaptureSource {
    pub fn from_resource(source: &ExtImageCaptureSourceV1) -> Option<CaptureSource>; // via CaptureSourceData
    pub fn is_alive(&self, toplevels: &ToplevelTracker) -> bool;
}

/// User data of every ext_image_capture_source_v1, whichever factory created it.
#[derive(Debug)]
pub struct CaptureSourceData { pub source: CaptureSource }   // Send + Sync (WeakOutput, Arc<str>)
```

### 7.2 Globals and requests

Both managers are version 1 globals with `CaptureGlobalData` (policy filter, §5.3).

* `ext_output_image_capture_source_manager_v1.create_source(source, output)`:
  `Output::from_resource(&output)` → `CaptureSource::Output(o.downgrade())`, else `Invalid`.
* `ext_foreign_toplevel_image_capture_source_manager_v1.create_source(source, toplevel_handle)`:
  `ForeignToplevelHandle::from_resource(&handle)`; closed or unknown → `Invalid`, else
  `Toplevel(handle.identifier().into())`.
* `destroy` on managers and sources: nothing to clean up (sessions keep a clone of the
  `CaptureSource`, not the resource — the protocol says sessions survive source destruction).

### 7.3 Hook for `skarn_portal_v1` (the workspace source)

```rust
/// Initialises a client-created `ext_image_capture_source_v1` (a `new_id` argument of a request
/// of another protocol, e.g. `skarn_portal_v1.create_workspace_source`).
pub fn init_source<D>(data_init: &mut DataInit<'_, D>, id: New<ExtImageCaptureSourceV1>, source: CaptureSource)
    -> ExtImageCaptureSourceV1
where D: Dispatch<ExtImageCaptureSourceV1, CaptureSourceData> + 'static
{ data_init.init(id, CaptureSourceData { source }) }

/// Creates a server-side source object for `client` (for a `new_id` argument of an event).
pub fn create_source<D>(dh: &DisplayHandle, client: &Client, source: CaptureSource)
    -> Result<ExtImageCaptureSourceV1, InvalidId>
where D: Dispatch<ExtImageCaptureSourceV1, CaptureSourceData> + 'static
{ client.create_resource::<ExtImageCaptureSourceV1, _, D>(dh, 1, CaptureSourceData { source }) }
```

### 7.4 What I need in `skarn_portal_v1` (owned by the protocol designer)

```xml
<request name="create_workspace_source">
  <description summary="capture source covering every output">
    Creates an ext_image_capture_source_v1 whose images show all outputs composed in the
    compositor's global layout (bounding box of the outputs, gaps black, at the largest output
    scale, at most 8192 pixels per side). Its buffer size changes when outputs are added,
    removed, moved, rescaled or change mode.
  </description>
  <arg name="source" type="new_id" interface="ext_image_capture_source_v1"/>
</request>
```

The dispatcher calls `capture::init_source(data_init, source, CaptureSource::Workspace)`.
`skarn-protocols` must generate against the **same** `wayland-protocols 0.32.13` types (declare it
as a workspace dependency and `use wayland_protocols::ext::image_capture_source::v1::server::ext_image_capture_source_v1`
in the generated server module; client side likewise). Recommendation for picker results: report
the chosen item as *output name* / *toplevel identifier* / *workspace* and let the portal create
the source through the standard managers (it already holds the `wl_output`s and toplevel handles);
no server-created objects are needed.

---

## 8. ext-image-copy-capture-v1 protocol layer

### 8.1 Objects and state ownership

All mutable state lives in `CaptureState` (main thread). Resource user data holds only ids, so it
is trivially `Send + Sync`:

```rust
pub struct SessionId(u64); pub struct FrameId(u64); pub struct CursorSessionId(u64); pub struct InFlightId(u64);
pub struct SessionData { pub id: SessionId }
pub struct FrameData { pub id: FrameId }
pub struct CursorSessionData { pub id: CursorSessionId }

pub struct Session {
    pub resource: ExtImageCopyCaptureSessionV1,
    pub client: ClientId,
    pub source: CaptureSource,
    pub kind: SessionKind,                     // Image { paint_cursors } | Cursor(CursorSessionId)
    pub constraints: Option<Constraints>,      // last batch sent
    pub stopped: bool,
    pub frame: Option<FrameId>,                // the one frame object allowed at a time
    pub delivered: u64,                        // frames that reached `ready`
    pub stale: bool,                           // the source may have changed while no frame was pending
    pub carry_damage: Vec<Rectangle<i32, Buffer>>, // damage of cancelled frames, reported with the next ready
    pub render: Option<SessionRender>,         // renderer-side state, owned by capture::render (§9.4)
    pub resize: ResizeDebounce,                // toplevel sources (§9.2)
}

pub struct FrameRecord {
    pub resource: ExtImageCopyCaptureFrameV1,
    pub session: SessionId,
    pub buffer: Option<WlBuffer>,
    pub damage: Vec<Rectangle<i32, Buffer>>,   // client damage_buffer rectangles
    pub state: FrameState,
}
pub enum FrameState { Building, Pending, InFlight(InFlightId), Finished }
```

### 8.2 Buffer constraints

```rust
#[derive(Clone, Debug, PartialEq)]
pub struct Constraints {
    pub size: Size<i32, Buffer>,
    pub shm: Vec<wl_shm::Format>,
    pub dmabuf: Option<DmabufConstraints>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct DmabufConstraints { pub device: libc::dev_t, pub formats: Vec<(Fourcc, Vec<Modifier>)> }
```

Image sessions:

* `shm_format`: `Xrgb8888`, `Argb8888`, `Xbgr8888`, `Abgr8888` (in that order; all are in the
  `wl_shm` global, `src/state.rs:467-475`).
* `dmabuf_device`: the renderer's render node, `render_node.dev_id().to_ne_bytes()` (the node
  also used by the default dma-buf feedback, `src/backend/mod.rs:432`).
* `dmabuf_format`: for each of the four fourccs, the modifiers of `renderer.render_formats()` with
  that fourcc, `Modifier::Invalid` excluded, encoded as host-endian `u64`s. Computed once in
  `device_added` (`src/backend/device.rs:185`) via `capture.set_render_device(render_node, &formats)`.
  If there is no renderer yet, `dmabuf` is `None` (shm only).
* `buffer_size`: per source, §9.2.

Cursor capture sessions (§8.5): `shm_format Argb8888` only, no dma-buf, `buffer_size` = cursor
image size at the source scale.

Sending: `buffer_size`, each `shm_format`, `dmabuf_device` (if any), each `dmabuf_format`, `done`.
Sent on session creation and whenever the computed constraints differ from `constraints`
(compared every capture pass for live sessions, which catches mode/scale/transform changes,
output layout changes, render-device changes, toplevel resizes after the debounce). When
constraints change, a `Pending` frame whose buffer no longer matches fails with
`buffer_constraints`; an `InFlight` frame is still delivered (it matched when rendered).

Buffer validation (`session.rs`):

```rust
pub enum CaptureBuffer { Dmabuf(Dmabuf), Shm { buffer: WlBuffer, format: wl_shm::Format } }
pub fn check_buffer(buffer: &WlBuffer, c: &Constraints) -> Result<CaptureBuffer, Mismatch>
```

* `buffer_type(buffer)` = `Dma`: `get_dmabuf(buffer)?.clone()`; size == `c.size`; one plane;
  not `y_inverted`; `(format.code, format.modifier)` listed in `c.dmabuf` (an `Invalid` modifier is
  never listed, so it is rejected — the portal must pass `LINEAR` explicitly, see Appendix B).
* `Shm`: `with_buffer_contents(buffer, |_, _, data| data)`; `data.format` ∈ `c.shm`, width/height
  == `c.size`, `stride >= width * 4`.
* anything else (single-pixel buffers, ...) → mismatch.

Mismatch → `failed(buffer_constraints)`.

### 8.3 Frame state machine

```
create_frame ──▶ Building ──attach_buffer/damage_buffer*──▶ Building
Building ──capture──▶ [no buffer → protocol error no_buffer]
                     [session stopped → failed(stopped), Finished]
                     [check_buffer fails → failed(buffer_constraints), Finished]
                     otherwise Pending; handler.capture_frame_pending(session, urgent)
                       urgent = delivered == 0 || session.stale || pipeline reset
Pending ──(render path: probe finds new content, or first frame)──▶ InFlight(id)
Pending ──source gone──▶ failed(stopped), Finished          (session gets `stopped` first)
Pending ──constraints changed & buffer mismatch──▶ failed(buffer_constraints), Finished
Pending ──buffer destroyed before render──▶ failed(unknown), Finished
InFlight ──GPU fence signalled (+ shm memcpy)──▶ transform, damage*, presentation_time, ready; Finished
InFlight ──render/bind/readback error──▶ failed(unknown) (bind error: buffer_constraints); Finished
any ──client destroys frame──▶ record removed; an InFlight result is discarded and its damage is
                               appended to session.carry_damage (reported with the next ready)
```

Events on success (in this order): `transform(normal)`, `damage` rectangles (§9.7),
`presentation_time`, `ready`. `wl_buffer.release` is never sent (spec: unused).

### 8.4 Protocol errors (all implemented)

| Object/request | Condition | Error |
|---|---|---|
| manager `create_session` | `options` not a valid bitfield (`WEnum::Unknown`) | `ext_image_copy_capture_manager_v1.error.invalid_option` |
| session `create_frame` | the session already has a frame object | `session.error.duplicate_frame` |
| frame `attach_buffer`, `damage_buffer` | after `capture` | `frame.error.already_captured` |
| frame `damage_buffer` | `x < 0 \|\| y < 0 \|\| width <= 0 \|\| height <= 0` | `frame.error.invalid_buffer_damage` |
| frame `capture` | no buffer attached | `frame.error.no_buffer` |
| frame `capture` | second `capture` | `frame.error.already_captured` |
| cursor session `get_capture_session` | second call | `cursor_session.error.duplicate_session` |

A session created on an `Invalid` source (or a gone source, or by a client whose access was
revoked) sends `stopped` right away and never constraints. `destroy` of a session removes it
(its frame objects stay, as the spec says; a later `capture` on them fails with `stopped`).

### 8.5 Cursor sessions (for ScreenCast `cursor_mode = Metadata`)

`create_pointer_cursor_session(session, source, pointer)`: one seat, so `pointer` only has to be a
live `wl_pointer`. State:

```rust
pub struct CursorSession {
    pub resource: ExtImageCopyCaptureCursorSessionV1,
    pub source: CaptureSource,
    pub capture_session: Option<SessionId>,   // set by get_capture_session (once)
    pub inside: bool,                         // enter sent, leave not yet
    pub position: Option<Point<i32, Buffer>>, // last position sent
    pub hotspot: Option<Point<i32, Buffer>>,  // last hotspot sent
    pub image_key: Option<CursorKey>,         // what the last cursor frame showed
}
pub enum CursorKey { Named { icon: CursorIcon, generation: u64, index: usize, scale_bits: u64 }, Surface { surface: ObjectId, commit: CommitCounter, scale_bits: u64 } }
```

Every capture pass (cheap; only when a cursor session exists):

* map the pointer to source buffer coordinates (`geometry::map_point`, §9.2): output → `(p - output.loc) × scale`; toplevel → `(p - window location) × scale × fit + fit offset`; workspace → `(p - bbox.loc) × S`;
* the cursor rectangle (image at the source scale around the hotspot) intersects the source
  rectangle and the cursor is not `Hidden` → if `!inside`: `enter`, then `position` (and `hotspot`
  when changed); if inside and moved: `position`. Otherwise if `inside`: `leave`;
* the cursor image changed (`CursorKey`) → new constraints if the size changed; a `Pending` frame
  of the cursor's capture session is rendered: named cursors are copied on the CPU from
  `CursorFrame::pixels` (premultiplied ARGB8888, `src/cursor.rs:51-71`, picked with
  `backend.cursor.icon(icon, scale, now)` `src/cursor.rs:216`) straight into the shm buffer
  (no GPU); client cursor surfaces are rendered on the GPU (surface tree at the source scale into
  an offscreen texture) and read back asynchronously. `hotspot` is sent before `ready` when it
  changed. The first frame of a cursor capture session is delivered as soon as the cursor is
  inside the source; while it is outside/hidden the frame stays pending ("the compositor may pause
  the session").

Position events are coalesced to at most one per capture pass. The portal combines the latest
position with each video buffer (SPA_META_Cursor) and can emit cursor-only buffers; video frames
of a Metadata stream come from an `options = 0` session, so moving the pointer no longer damages
them.

### 8.6 Testability: `CaptureHandler`

The protocol layer is written the Smithay way (`impl<D> Dispatch<I, U, D> for CaptureState where D: CaptureHandler`
+ a `delegate_capture!(Skarn)` macro), so tests can drive it with a fake state:

```rust
pub trait CaptureHandler:
    GlobalDispatch<ExtImageCopyCaptureManagerV1, CaptureGlobalData> + Dispatch<ExtImageCopyCaptureManagerV1, ()>
    + Dispatch<ExtImageCopyCaptureSessionV1, SessionData> + Dispatch<ExtImageCopyCaptureFrameV1, FrameData>
    + Dispatch<ExtImageCopyCaptureCursorSessionV1, CursorSessionData>
    + GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, CaptureGlobalData> + Dispatch<ExtOutputImageCaptureSourceManagerV1, ()>
    + GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, CaptureGlobalData>
    + Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()>
    + Dispatch<ExtImageCaptureSourceV1, CaptureSourceData>
    + ForeignToplevelListHandler + 'static
{
    fn capture_state(&mut self) -> &mut CaptureState;
    /// Constraints of `source` now; `None` when the source is gone (the session is stopped).
    fn capture_constraints(&mut self, source: &CaptureSource, kind: &SessionKind) -> Option<Constraints>;
    /// A frame of `session` became pending. `urgent`: produce a frame even if nothing changes
    /// (first frame, or the source changed while no frame was pending).
    fn capture_frame_pending(&mut self, session: SessionId, urgent: bool);
}
```

Render-side API on `CaptureState` (used by `capture::render` in Skarn, and by the fake in tests):

```rust
impl CaptureState {
    pub fn pending_frame(&self, session: SessionId) -> Option<PendingFrame>;   // frame id, CaptureBuffer, client damage
    pub fn frame_in_flight(&mut self, frame: FrameId, in_flight: InFlightId);
    pub fn frame_ready(&mut self, frame: FrameId, damage: &[Rectangle<i32, Buffer>], presented: Duration);
    pub fn frame_failed(&mut self, frame: FrameId, reason: FailureReason);
    pub fn update_constraints(&mut self, session: SessionId, c: Option<Constraints>); // None = stop
    pub fn stop_session(&mut self, session: SessionId);
    pub fn stop_all(&mut self);                                  // e.g. a future "stop sharing" binding
    pub fn active_sessions(&self) -> usize;                      // for a "screen is shared" indicator
    pub fn is_capturing(&self, source: &CaptureSource) -> bool;
}
```

---

## 9. Rendering captures

### 9.1 Rules common to every source

* The renderer is switched to `OutputColorState::SDR` (`renderer.set_output_color`) before any
  capture render; the next output render sets its own state again (`src/backend/surface.rs:584`).
  Element lists for captures are built with `OutputColorState::SDR` too, so the pointer is the
  **unconverted** `CursorFrame::buffer` (sRGB) and no HDR-converted copy is ever sampled.
* Buffers are rendered upright; `OutputDamageTracker::new(size, scale, Transform::Normal)`;
  `transform` event = `normal`.
* Compositor overlays (picker, shortcut dialogs, debug overlays) are **not** in capture element
  lists: capture lists are built by `capture::scene`, which never sees `render_frame`'s `custom`
  list. **Contract for the UI designer:** overlay elements go into `custom` in `render_frame`
  (`src/backend/surface.rs:586-618`), never into `output_elements`.
* No rounded-corner clip for toplevel captures; output/workspace captures show decorations and
  rounding exactly as on screen.
* Clear colour: output = `CLEAR_COLOR` / `CLEAR_COLOR_FULLSCREEN` (same as display,
  `src/backend/render_elements.rs:53-57`); toplevel = transparent `(0,0,0,0)`; workspace =
  opaque black (gaps).
* Direct scanout is irrelevant: captures import the scanned-out client buffer as a texture
  (cached per `WeakDmabuf`) and draw it; plane assignment of the display is untouched.

### 9.2 Source geometry (`src/capture/geometry.rs`, pure and unit-tested)

```rust
pub struct SourceGeometry {
    pub size: Size<i32, Physical>,        // == buffer_size
    pub scale: Scale<f64>,                // scale the elements are built at (tracker scale)
    pub origin: Point<f64, Logical>,      // global logical point shown at buffer (0,0) (before fit)
    pub fit: Option<Fit>,                 // toplevel letterboxing during a resize
}
pub struct Fit { pub factor: f64, pub offset: Point<i32, Physical> }
```

| Source | Size | Scale | Notes |
|---|---|---|---|
| Output | `output.current_transform().transform_size(mode.size)` | `output.current_scale().fractional_scale()` | upright; elements identical to the display's (positions in output-local physical px) |
| Toplevel | `window.geometry().size.to_physical_precise_round(scale)`, clamped to the device's `max_image_dimension2_d` | scale of the window's primary scan-out output (`surface_primary_scanout_output` of the root), else the output with the largest overlap, else `TrackedToplevel::last_scale`, else the first output's | geometry excludes CSD shadows; popups outside it are clipped |
| Workspace | `ceil(bbox.size × S)` | `S = max output scale`, reduced so `max(w, h) ≤ 8192` | bbox = union of `space.output_geometry(o)`; gaps black |
| Cursor session | cursor image size at the source's scale | source scale | |

Toplevel resize debounce (`ResizeDebounce { first_change: Option<Instant>, last_change: Option<Instant>, target: Size }`):
when the desired size differs from the constraints, keep rendering into the old size in *fit
mode* (`factor = min(bw/cw, bh/ch)`, content centred, transparent around it); send new
constraints once the desired size has been stable for 200 ms or 1 s after the first change,
whichever comes first. A scale change of the window (moved to another output) is treated the same
way. Examples to pin in unit tests: 2560x1440@1 + 1920x1080@2 side by side → bbox 4480x1440,
S=2 → 8960x2880 → clamped S=8192/4480 → 8192x2633; rotated 1920x1080 output at 90° → 1080x1920.

### 9.3 Element lists per source (`src/capture/scene.rs`)

Backend refactor (`src/backend/render_elements.rs`): `output_elements` gains an explicit scale:

```rust
pub fn output_elements_at(output: &Output, space: &Space<Window>, decorations: &mut Decorations,
    custom: Vec<SkarnRenderElement>, renderer: &mut VulkanRenderer, color: &OutputColorState,
    scale: Scale<f64>) -> (Vec<SkarnRenderElement>, Color32F, OutputContent);
// output_elements(..) keeps its signature and calls output_elements_at with the output's scale
// (replaces the two `let scale = ...` at :430 and :461).
```

Capture pointer (uses the existing `pointer_elements`, `src/backend/render_elements.rs:295`):

```rust
pub fn capture_pointer_elements(renderer: &mut VulkanRenderer, cursor: &Cursor, status: &CursorImageStatus,
    pointer: Point<f64, Logical>, origin: Point<f64, Logical>, scale: Scale<f64>, now: Duration) -> Vec<SkarnRenderElement> {
    let icon = match status { CursorImageStatus::Named(icon) => *icon, _ => CursorIcon::Default };
    let frame = cursor.icon(icon, scale.x, now);
    // SDR: the frame's own sRGB buffer; a client cursor surface is drawn as its surface tree.
    pointer_elements(renderer, status, &frame, &frame.buffer, None, pointer - origin, scale, &OutputColorState::SDR)
}
```

* **Output scene** (native, built once per output hook): `[pointer (if the pointer is on the output)] ++ [dnd icon] ++ output_elements_at(.., custom = [], SDR, output scale)`.
  Kept as `Rc<Vec<SkarnRenderElement>>` with `pointer_len`; sessions with `paint_cursors` use
  `&scene[..]`, the others and the mirror use `&scene[pointer_len..]`.
* **Toplevel**: `window.render_elements(renderer, loc, scale', 1.0)` (includes xdg popups) with
  `scale' = scale × fit.factor`, `loc = fit.offset - window.geometry().loc.to_physical_precise_round(scale')`,
  each wrapped `ColorManaged::new(e, descriptions.get(e.id()), &SDR)` using `SurfaceDescriptions::add_window`
  (`src/backend/render_elements.rs:233-261`). X11 companions: override-redirect windows in the
  space whose `X11Surface::pid()` equals the captured window's and whose bbox overlaps it are drawn
  above it at their relative position (menus/tooltips of X11 apps are separate override-redirect
  windows). Pointer on top when `paint_cursors` and the pointer is inside the window geometry
  (never for minimized windows).
* **Workspace**: `[pointer at S] ++ [one TextureRenderElement per output mirror]` with
  `location = ((o.loc - bbox.loc) × S)` physical and `size = Some(o.size)` (logical, so the tracker
  scales it by S), built with `TextureRenderElement::from_texture_render_buffer` so mirror damage
  flows into the workspace probe.

### 9.4 `ScenePipeline`: probe + painter + damage injector

```rust
pub(crate) struct SessionRender { pipeline: ScenePipeline, staging: Option<VulkanTexture>, geometry: SourceGeometry }

pub(crate) struct ScenePipeline {
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    probe: OutputDamageTracker,        // OutputDamageTracker::new(size, scale, Normal)
    painter: OutputDamageTracker,      // idem
    painter_primed: bool,
    injector: DamageInjector,
    history: DamageHistory,
}

/// Damage of the last delivered frames and which frame each client buffer holds.
pub(crate) struct DamageHistory {
    next_index: u64,
    frames: VecDeque<(u64, Vec<Rectangle<i32, Physical>>)>,  // last 16 frames
    fills: HashMap<ObjectId, u64>,                             // wl_buffer id -> frame it holds (≤ 32, pruned when dead)
}
impl DamageHistory {
    /// What must be redrawn in `buffer` for the next frame: `new` ∪ client damage ∪ the damage
    /// of every frame the buffer missed; the whole buffer when the buffer is unknown or older
    /// than the history.
    pub fn stale(&self, buffer: &ObjectId, client: &[Rectangle<i32, Physical>], new: &[Rectangle<i32, Physical>]) -> Vec<Rectangle<i32, Physical>>;
    pub fn record(&mut self, buffer: ObjectId, new: Vec<Rectangle<i32, Physical>>);
}

/// Invisible full-buffer element that reports `rects` as fresh damage (commit bumped whenever
/// rects is non-empty), forcing the painter to clear and redraw them. Never drawn, never opaque.
pub(crate) struct DamageInjector { id: Id, commit: CommitCounter, size: Size<i32, Physical>, rects: Vec<Rectangle<i32, Physical>> }
// Element: geometry = Rectangle::from_size(size); damage_since(_, Some(c)) if c == commit → empty,
// else rects; opaque_regions empty; RenderElement<VulkanRenderer>::draw → Ok(()).

/// What the trackers are fed (hand-written enum delegating Element/RenderElement).
pub(crate) enum PaintElement<'a> { Injector(&'a DamageInjector), Scene(&'a SkarnRenderElement), Texture(&'a TextureRenderElement<VulkanTexture>) }
```

Per pending frame:

1. `new = probe.damage_output(1, &elements)`. `None` → no new content: the frame stays
   pending (unless first frame: the first call always returns full damage because the tracker has
   no size yet). Smithay returns early without updating its state when nothing changed, so
   consecutive probes report exactly "changed since the last delivered frame".
2. `stale = history.stale(buffer, client_damage, new)` (dma-buf) — the injector gets
   `stale` and sits first in the painter list (z-index 0, full geometry: its presence never adds
   damage by itself).
3. `painter.render_output(renderer, &mut fb, if painter_primed {1} else {0}, &[injector, elements..], clear)`.
   With age 1 the painter assumes the target holds its previous frame; the injector adds everything
   the actual buffer is missing, so the result is exact for any buffer rotation.
4. `history.record(buffer, new)`; reported damage = `new ∪ carry_damage` (§9.7).
5. Any failure after the probe (bind, render) resets the pipeline (`ScenePipeline::new`), so the
   next frame is full; the probe must never have "consumed" damage that was not delivered.

A new pipeline is created when `SourceGeometry.size` or `.scale` (incl. fit factor) changes.

### 9.5 dma-buf path (zero copy)

```rust
let mut target = dmabuf.clone();                  // Dmabuf is Arc-backed; keeps the fds alive
let mut fb = renderer.bind(&mut target)?;         // Bind<Dmabuf>: cached import (COLOR_ATTACHMENT)
let sync = pipeline.painter.render_output(renderer, &mut fb, age, &paint, clear)?.sync;
```

Bind errors (modifier/layout the driver refuses) → `failed(buffer_constraints)`. The render's
`SyncPoint` is watched (§9.7). The `InFlight` keeps the `Dmabuf` clone and the element list
(`Rc<Vec<..>>` or owned `Vec`) until the fence signals: the elements hold Smithay `Buffer`
clones, so client buffers (and their explicit-sync release points) are released only after the
capture has finished reading them.

### 9.6 shm path

1. `staging` = per-session offscreen texture (`Offscreen::<VulkanTexture>::create_buffer`,
   `Fourcc::Argb8888` for `Argb/Xrgb8888`, `Fourcc::Abgr8888` for `Abgr/Xbgr8888`, so the byte
   order matches the shm buffer). The painter renders into it (age 1 after the first frame, no
   injector: the staging texture always holds the latest frame).
2. `region = bbox(history.stale(shm buffer, client damage, new))`.
3. `renderer.copy_texture_async(&staging, region, fourcc)` (new, §13.3) → `PendingReadback { mapping, fence }`.
4. On fence: `renderer.map_texture(&mapping)` (non-blocking now), then
   `with_buffer_contents_mut(&wl_buffer, |ptr, len, data| ...)` copies `region.h` rows of
   `region.w * 4` bytes to `ptr + data.offset + (y * data.stride) + x * 4` with bounds checks
   against `len`. A buffer that died meanwhile → `failed(unknown)`.

Cost: up to 33 MB `memcpy` for a full 4K frame on the main thread (~3-8 ms); only damaged
regions are copied afterwards. shm is the compatibility path (grim screenshots); the portal must
use dma-buf.

### 9.7 Completion, damage reporting, presentation time

```rust
fn watch_fence(handle: &LoopHandle<'static, Skarn>, sync: &SyncPoint /* or OwnedFd */, id: InFlightId) {
    if sync.is_reached() { handle.insert_idle(move |s| s.capture_gpu_done(id)); return; }
    match sync.export() {                                   // VulkanFence::export = dup(sync_file)
        Some(fd) => { let _ = handle.insert_source(Generic::new(fd, Interest::READ, Mode::OneShot),
                         move |_, _, s| { s.capture_gpu_done(id); Ok(PostAction::Remove) }); }
        None => { let _ = sync.wait(); handle.insert_idle(move |s| s.capture_gpu_done(id)); }
    }
}
```

`Skarn::capture_gpu_done(id)`: remove the `InFlight`; shm → copy; if the frame still exists send
the events; drop the kept elements/targets (releases client buffers).

* **Damage**: `new` (probe damage, buffer coordinates, already clipped) ∪ `carry_damage`,
  merged with Smithay's rectangle helpers; more than 16 rectangles → one bounding box. First
  frame of a session → one full rectangle (the probe gives it).
* **presentation_time**: output sources → the `frame_target` passed to `render_surface` (the
  predicted vblank of the frame whose content was captured, `src/backend/surface.rs:844`);
  toplevel/workspace/cursor → `clock.now()` at render time. `tv_sec_hi = (secs >> 32) as u32`,
  `tv_sec_lo = secs as u32`, `tv_nsec = subsec_nanos()`.
* No capture-side explicit sync exists in ext-image-copy-capture-v1; waiting for our own
  `sync_file` before `ready` is required on NVIDIA and harmless elsewhere (<1 ms GPU latency). If a
  future protocol version adds acquire/release timelines, `ready` can be sent immediately with the
  render fence as the release point.

---

## 10. Scheduling

### 10.1 Output hook

`Skarn::capture_after_output_render(node, crtc, frame_target)` (in `src/capture/render.rs`) is
called from `render_surface` right after `self.post_repaint(..)` in the Ok arm
(`src/backend/surface.rs:916`) and at the top of the Err arm for every failure except
`DeviceInactive` (captures do not depend on the KMS commit succeeding). The DRM frame is already
queued at that point, so the hook never delays the flip; it is skipped when `render_surface` bails
out because a flip is pending (`:892-896`, the vblank reschedules it).

```
if !capture.output_needs(&output) { return }   // no sessions, no mirror consumer, no due thumbnail
renderer.set_output_color(SDR)
scene = build output scene (native, SDR)                      // §9.3
for session on this output:
    if frame pending → probe/paint (§9.4-9.6) with presented = frame_target
    else if the output content may have changed → session.stale = true
if workspace sessions exist → mirror(output).update(&scene[pointer_len..])   // §11
for due output thumbnails → view.update(thumb-scale scene) + downscale      // §12
keep_alive.push((sync, scene.clone())) for mirror/thumbnail renders
```

Frame requests: `capture_frame_pending(session, urgent)` for an output source calls
`schedule_repaint_output(&output)` only when `urgent` (first frame, or `stale`), otherwise the
frame waits for the next natural repaint (a change on that output). Result: output captures happen
at most once per refresh, aligned with the output's own frames, triggered by exactly the events
that change the output (commits, pointer motion `src/input.rs:308`, layout, decorations, config).

### 10.2 Capture pass

`Skarn::capture_refresh()` is called once per main-loop iteration after `refresh_focus`
(`src/backend/mod.rs:275`). It returns immediately when there is nothing to do
(`capture.is_idle()`: no sessions, cursor sessions, thumbnails, keep-alives, and the toplevel list
is clean). Otherwise, in order:

1. `toplevels.sync(..)` if dirty; stop sessions/thumbnails of vanished toplevels and outputs.
2. Recompute constraints of live sessions (§8.2); debounce toplevel resizes (§9.2).
3. Pointer bookkeeping: compare pointer location / `cursor_status` / cursor frame with the last
   pass; mark `paint_cursors` toplevel/workspace sessions and cursor sessions dirty; emit cursor
   session events (§8.5).
4. Toplevel sessions with a pending frame and (dirty or urgent): build the toplevel list, probe,
   paint. Rate cap: one render per session per 4 ms (a trailing timer re-runs the pass).
5. Workspace sessions with a pending frame and (a mirror changed, cursor moved, or urgent): compose.
6. Due toplevel and workspace thumbnails; if any thumbnail changed call
   `self.on_capture_thumbnails_updated()` (implemented by the picker module).
7. Prune `keep_alive` entries whose sync point is reached.

Dirty sources for toplevels: `CompositorHandler::commit` calls
`self.capture.client_committed(&client_id)` (a `HashSet<ClientId>` insert, only when captures or
thumbnails on toplevels exist) — client granularity is a cheap superset (XWayland marks every X11
capture dirty); the probe filters false positives. Commits made while no frame was pending set
`stale`, so the next `capture` request is urgent and rendered in the next pass.

### 10.3 Frame callbacks for captured windows

A captured window that is occluded, off-screen or on no output gets frame callbacks only once per
second from `post_repaint` (`throttle = 1 s`, `src/state.rs:793`), which would make its stream
1 fps. After a toplevel frame is delivered, if the window's root surface has no primary scan-out
output, send callbacks explicitly:

```rust
if let Some(output) = self.space.outputs().next().cloned() {
    window.send_frame(&output, self.clock.now(), None, |_, _| Some(output.clone()));
}
```

The consumer's pace (portal capture requests) thus drives the hidden window's frame rate.
Minimized windows are `Suspended` (`src/shell.rs:748-786`); most toolkits stop drawing, so a shared
minimized window shows its last frame (documented; see open questions).

---

## 11. Workspace source and mirrors

```rust
pub(crate) struct SceneView {
    size: Size<i32, Physical>,
    scale: Scale<f64>,
    tracker: OutputDamageTracker,
    buffer: TextureRenderBuffer<VulkanTexture>,     // offscreen Abgr8888 texture + DamageBag
    primed: bool,
}
impl SceneView {
    pub fn new(renderer: &mut VulkanRenderer, size: Size<i32, Physical>, scale: Scale<f64>) -> Result<Self, VulkanError>;
    /// Renders `elements` (damage only) into the texture; returns the sync point if anything was drawn.
    pub fn update(&mut self, renderer: &mut VulkanRenderer, elements: &[PaintElement<'_>], clear: Color32F) -> Result<Option<SyncPoint>, VulkanError> {
        // self.buffer.render().draw(|tex| { let mut fb = renderer.bind(tex)?;
        //     let r = self.tracker.render_output(renderer, &mut fb, if self.primed {1} else {0}, elements, clear)?;
        //     Ok(r.damage.map(to_buffer_rects).unwrap_or_default()) })
    }
    pub fn element(&self, location: Point<f64, Physical>, size: Size<i32, Logical>) -> TextureRenderElement<VulkanTexture>;
}
```

* One **mirror** per output (`HashMap<OutputKey, SceneView>`, native size and scale, SDR, no
  pointer) exists while at least one workspace session exists. It is updated in the output hook
  on **every** repaint of that output (damage-only, cheap), not only when a frame is pending,
  because an idle output would otherwise leave a stale mirror.
* The workspace session's probe/painter run over `[pointer] ++ mirror elements` in the capture
  pass. Mirror damage reaches the probe through the `TextureRenderBuffer` damage snapshots.
* First frame: `schedule_repaint_all()` and wait until every output has a mirror or 100 ms passed
  (missing outputs render black), so the first image is complete.
* Mirrors are dropped when the last workspace session ends or their output is removed.

Why not render every output's elements directly into the workspace buffer: a window spanning two
outputs is in both outputs' lists (double blending of translucent windows) and windows hanging
into the gaps between differently sized outputs would appear although no screen shows them; both
need per-output clipping the damage tracker cannot express. Mirrors give exact "what each screen
shows" composition for one extra damage-only pass per output.

---

## 12. Live thumbnails for the compositor-drawn picker

API (the UI designer relies on this):

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThumbnailId(u64);

pub struct ThumbnailSpec {
    pub source: CaptureSource,              // Output(WeakOutput) | Toplevel(ToplevelId) | Workspace
    pub max_size: Size<i32, Physical>,      // bounding box, physical pixels of the output that shows it
    pub max_fps: u32,                       // refresh cap; 0 = one snapshot; picker default 15
    pub paint_cursor: bool,                 // normally false
}

impl CaptureState {
    pub fn thumbnail_create(&mut self, spec: ThumbnailSpec) -> ThumbnailId;   // first image at the next repaint/pass
    pub fn thumbnail_destroy(&mut self, id: ThumbnailId);
    pub fn thumbnail_view(&self, id: ThumbnailId) -> Option<ThumbnailView<'_>>; // None until the first image exists
    pub fn toplevels(&self) -> impl Iterator<Item = ToplevelInfo<'_>>;       // identifier, &Window, title, app_id
}
pub struct ThumbnailView<'a> {
    pub size: Size<i32, Physical>,          // aspect-fitted inside max_size
    pub source_alive: bool,                 // false once the output/window went away
    buffer: &'a TextureRenderBuffer<VulkanTexture>,
}
impl ThumbnailView<'_> {
    /// Element at `location` (physical, output-local) drawn at `size` logical; untagged = sRGB SDR.
    pub fn element(&self, location: Point<f64, Physical>, size: Size<i32, Logical>, alpha: f32) -> TextureRenderElement<VulkanTexture>;
}
// Implemented by the picker module: schedule a repaint of the outputs that show thumbnails.
impl Skarn { pub fn on_capture_thumbnails_updated(&mut self); }
```

The picker adds a `SkarnRenderElement` variant `Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>`
(tagged `ImageDescription::SDR_SRGB`, so HDR outputs convert it like any SDR content; it may use
`with_corner` for rounded thumbnails). Thumbnails never contain overlays (§9.1), so an output's
thumbnail does not show the picker drawn on it (no hall of mirrors) and picker animations never
dirty thumbnails.

Rendering (quality without mipmaps):

* fit factor `f = min(max.w / src.w, max.h / src.h, 1)`; thumbnail size = `src × f`;
* a `SceneView` renders the source **directly at `2f × native scale`** (capped at native), then a
  2:1 bilinear draw into the thumbnail texture (`Frame::render_texture_from_to`, which is an exact
  2×2 box filter at exactly 2:1). The view is persistent and damage-tracked; the downscale redraws
  the whole thumbnail (tiny).
* Output thumbnails update in the output hook (scene built at the view scale), toplevel thumbnails
  in the capture pass (window elements at the view scale, without decorations, same as the
  capture); the workspace thumbnail is composed from the per-output thumbnails' textures (hidden
  internal output thumbnails are created when the picker did not ask for them).
* Throttle: an update happens only when the view got damage and `now - last ≥ 1/max_fps`; a
  skipped update arms a trailing timer (`schedule_repaint_output` for outputs, a pass for
  toplevels).
* Memory: view (2× thumbnail) + thumbnail ≈ 1.6 MB for a 384x216 slot; 20 windows ≈ 32 MB.
* `SKARN_DEBUG_THUMBNAILS=1` draws every thumbnail in a strip at the top-left of each output (via
  `custom`), to test this work package before the picker exists.

---

## 13. Renderer changes

### 13.1 Growable frame-slot ring (`src/render/mod.rs`, `src/render/frame.rs`)

Today `VulkanFrame::begin` takes `next_slot` round-robin (`frame.rs:226`) and `prepare_slot`
waits on its previous timeline value (`mod.rs:511-513`): with one output render plus a few
capture/mirror/thumbnail renders per refresh, the 4th render blocks the compositor thread on the
GPU. Change:

```rust
const MAX_FRAME_SLOTS: usize = 16;
fn create_slot(&self) -> Result<FrameSlot, VulkanError>;          // factored out of with_device (:302-327)
/// A slot whose previous submit completed; grows the ring before it ever waits.
pub(crate) fn acquire_slot(&mut self) -> Result<usize, VulkanError> {
    let completed = self.completed_value()?;
    if let Some(i) = pick_free_slot(self.slots.iter().map(|s| s.value), completed, self.next_slot) { return Ok(i); }
    if self.slots.len() < MAX_FRAME_SLOTS { let s = self.create_slot()?; self.slots.push(s); return Ok(self.slots.len() - 1); }
    Ok(oldest_slot(..))                                           // prepare_slot waits for it, as today
}
/// Pure, unit-tested: first index starting at `start` whose value <= completed.
fn pick_free_slot(values: impl Iterator<Item = u64>, completed: u64, start: usize) -> Option<usize>;
```

`VulkanFrame::begin` calls `acquire_slot` then `prepare_slot`; `finish_internal` sets
`next_slot = (slot + 1) % slots.len()`. `Drop` already destroys every slot (`mod.rs:624-629`).

### 13.2 Offscreen textures: `Offscreen<VulkanTexture>` + `Bind<VulkanTexture>`

* `TextureKind::Offscreen` (`src/render/texture.rs:76-84`): device-local, `OPTIMAL` tiling, usage
  `COLOR_ATTACHMENT | SAMPLED | TRANSFER_SRC | TRANSFER_DST`, identity swizzle (only alpha
  fourccs are allowed: `Argb8888`, `Abgr8888`, `Argb2101010`, `Abgr2101010`, `Abgr16161616f`),
  layout `UNDEFINED` until first rendered, `SHADER_READ_ONLY_OPTIMAL` between uses. `initialized`
  (existing `AtomicBool`) = rendered at least once.
* `src/render/offscreen.rs`: `create_offscreen_image(device, entry, size) -> Result<ImportedImage, VulkanError>`
  (vkCreateImage, `get_image_memory_requirements2`, dedicated `DEVICE_LOCAL` allocation, bind,
  view). `FormatSupport` gains `offscreen_formats: Vec<Fourcc>` (optimal-tiling features ⊇
  `COLOR_ATTACHMENT | COLOR_ATTACHMENT_BLEND | SAMPLED_IMAGE | TRANSFER_SRC`).
* `impl Offscreen<VulkanTexture> for VulkanRenderer { fn create_buffer(&mut self, format, size) }`
  (size checked against `max_image_dimension2_d`).
* `VulkanTarget` gets a backing enum (all users are inside `src/render/`):

```rust
pub struct VulkanTarget<'buffer> { backing: TargetBacking<'buffer> }
enum TargetBacking<'b> { Dmabuf { dmabuf: &'b Dmabuf, image: Arc<TargetImage> }, Texture(&'b VulkanTexture) }
impl VulkanTarget<'_> {
    pub fn dmabuf(&self) -> Option<&Dmabuf>;           // selftest.rs:158/:173 adapt
    pub(super) fn image(&self) -> vk::Image; pub(super) fn view(&self) -> vk::ImageView;
    pub(super) fn vk_format(&self) -> vk::Format; pub(super) fn extent(&self) -> vk::Extent2D;
}
impl Bind<VulkanTexture> for VulkanRenderer {
    fn bind<'a>(&mut self, target: &'a mut VulkanTexture) -> Result<VulkanTarget<'a>, VulkanError>; // Offscreen kind only
}
```

* `VulkanFrame::begin` (`frame.rs:244-270`): Texture backing acquire =
  `image_barrier(img, if initialized {SHADER_READ_ONLY_OPTIMAL} else {UNDEFINED}, COLOR_ATTACHMENT_OPTIMAL, IGNORED, IGNORED, FRAGMENT_SHADER|TRANSFER, SHADER_SAMPLED_READ|TRANSFER_READ, COLOR_ATTACHMENT_OUTPUT, COLOR_ATTACHMENT_READ|WRITE)`.
  `finish_internal` (`frame.rs:548-562`): release = `COLOR_ATTACHMENT_OPTIMAL → SHADER_READ_ONLY_OPTIMAL`,
  `COLOR_ATTACHMENT_OUTPUT/WRITE → FRAGMENT_SHADER|TRANSFER / SAMPLED_READ|TRANSFER_READ`, then
  mark `initialized`. Later submissions on the same queue are ordered by these barriers.
* Sampling: `sample_layout()` → `SHADER_READ_ONLY_OPTIMAL` for `Offscreen`; `acquire_foreign`
  already skips non-dma-buf kinds; `render_texture_from_to` skips (returns `Ok`) an Offscreen
  texture that is not yet initialized.
* `ExportMem::copy_framebuffer` / `copy_texture` for Offscreen: generalise `CopySource::Uploaded`
  to `CopySource::Optimal` (`SHADER_READ_ONLY_OPTIMAL ↔ TRANSFER_SRC_OPTIMAL`, `export.rs:155-171`).

Alternative considered: GBM-allocated dma-bufs as offscreen targets (no renderer change). Rejected:
dedicated imports, foreign-queue barriers on every use and GBM traps on NVIDIA for an internal
texture that never leaves the GPU.

### 13.3 Asynchronous readback

```rust
pub struct PendingReadback { pub mapping: VulkanTextureMapping, pub fence: Option<OwnedFd> /* None = already done */ }
impl VulkanRenderer {
    pub fn copy_texture_async(&mut self, texture: &VulkanTexture, region: Rectangle<i32, Buffer>, format: Fourcc)
        -> Result<PendingReadback, VulkanError>;
}
```

Same recording as `copy_image_region` (`export.rs:103-255`) but submitted with an exportable
`VkFence` (created per call; `Retire::Fence(vk::Fence)` destroys it after the timeline passes the
submit, never while pending) and `get_fence_fd(SYNC_FD)`. Because the fence and the timeline value
signal from the same batch, `map_texture` after the fd signalled does not block.

---

## 14. Performance and GPU synchronisation

* **Never stall the output frame:** the output hook runs after `queue_frame`; captures are
  submitted after the output's render on the same queue; KMS waits only on the output's own fence
  (`IN_FENCE_FD`). No CPU wait anywhere on the capture path (fences in calloop; slot ring grows
  instead of blocking).
* **CPU per output capture frame:** element list build (the same work as the display path,
  ~50-200 µs), two damage computations, command recording. Target < 0.5 ms per session.
* **GPU:** damage-only redraws; a full 4K frame is a handful of textured quads.
* **VRAM:** no per-session copies for dma-buf; shm: one staging texture per session (33 MB at 4K);
  workspace: one mirror per output; thumbnails §12.
* **Explicit sync:** client buffers sampled by captures are ready at commit time (Smithay's
  syncobj blockers); release points fire only after the capture fence (kept elements).
  Capture buffers themselves have no fences in the protocol; `ready` follows our fence.
* **Pacing:** output captures ≤ refresh rate; toplevel captures ≤ 250/s and paced by the
  consumer's `capture` requests; the portal should request frames at the negotiated PipeWire rate.

---

## 15. Lifetimes and failure matrix

| Event | Effect |
|---|---|
| Output unplugged/disabled (`remove_output`, `src/backend/device.rs:560`) | `capture.output_removed(&output)`: its sessions → `stopped` + `failed(stopped)`; mirror and thumbnails dropped (`source_alive = false`); workspace sessions get new constraints |
| Output mode/scale/transform/position change | constraints re-sent (output: size; workspace: bbox/S); pending mismatching frames `failed(buffer_constraints)`; pipelines reset |
| Window closed / X11 unmapped | toplevel list sends `closed`; sessions `stopped`; thumbnails dead |
| Window minimized | stays listed; no new frames (suspended, no commits); `paint_cursors` never draws the pointer |
| Window resized / moved to another scale | fit mode, then debounced constraints (§9.2) |
| Client destroys frame while `InFlight` | GPU completes, result discarded, damage carried to next frame |
| Client destroys attached `wl_buffer` before render | `failed(unknown)` |
| Client disconnects | all its objects destroyed → sessions/frames removed; in-flight entries run to completion and only drop resources |
| Policy tightened | sessions of non-allowed clients stopped |
| VT switch (session paused) | output hooks do not run; capture pass skips rendering while `!session.is_active()`; frames stay pending |
| Renderer error / device lost | `failed(unknown)`; pipelines reset; if the render node changes, constraints re-sent |
| Dma-buf bind failure | `failed(buffer_constraints)` |
| Capture requested on a stopped session | `failed(stopped)` |

---

## 16. Configuration and documentation

* `[capture] clients` (§5.3) in `src/config/mod.rs` (`Config.capture: CaptureConfig`,
  `deny_unknown_fields`), `config.example.toml`, README table.
* `docs/ARCHITECTURE.md`: new "Screen capture (src/capture)" section (protocols, SDR rule,
  scheduling, probe/painter, workspace mirrors, thumbnails, policy); renderer section: offscreen
  textures, growable slots, async readback; `wp_security_context_v1` in the Wayland state list.
* README: "Screen capture and sharing" (what works: grim, wl-screenrec, the portal; the policy;
  HDR is captured as SDR; window capture shows the client area only).

---

## 17. Testing strategy

1. **Pure unit tests** (`cargo test`, no GPU): `geometry.rs` (sizes, workspace clamp, fit,
   cursor mapping, rotated outputs), `DamageHistory::stale/record` (buffer rotation of 2-8
   buffers, unknown buffer → full, history overflow → full, client damage union),
   `pick_free_slot`, policy predicates, config parsing, damage merging (>16 rects → bbox).
2. **In-process protocol harness** (`src/capture/tests.rs`): a `TestState` implementing
   `CaptureHandler` (+ Smithay `ShmHandler`/`OutputHandler`/`ForeignToplevelListHandler`) served by a
   `wayland_server::Display<TestState>`; a `wayland_client::Connection::from_socket` client on the
   other end of a `UnixStream::pair()`, pumped in one thread (client flush → `dispatch_clients` →
   `flush_clients` → client read/dispatch, until a `wl_display.sync` callback arrives). The fake
   `capture_frame_pending` completes frames immediately with scripted damage. Cases: constraints
   batch order and content; every protocol error in §8.4; `duplicate_frame`; capture on stopped
   session; source from a destroyed output/closed toplevel → `stopped`; buffer size/format
   mismatch → `failed(buffer_constraints)`; constraints change with a pending frame; policy
   visibility per `ClientRole` (a sandboxed/`Regular`+`portal` client sees no capture globals, the
   portal does); frame destroyed mid-flight → carry damage reported next.
3. **Renderer self test** (`skarn --test-renderer`, any session, render node only): growable slots
   (32 back-to-back frames, ring grows, results correct); offscreen texture render → sample into a
   dma-buf target → readback; persistence of offscreen content across two frames with partial
   damage; `copy_framebuffer` from a texture target; `copy_texture_async` fence becomes readable
   and pixels match; X/A fourcc byte orders.
4. **Live tests on a TTY session** with `examples/capture-probe.rs` (root package example, deps:
   wayland-client, wayland-protocols client+staging, gbm, png): `--output NAME | --toplevel APP_ID`,
   `--shm | --dmabuf`, `--cursor`, `--paint-cursors`, `--frames N`, `--out DIR`; prints constraints,
   per-frame damage/latency/presentation time, writes PNGs; for dma-buf it allocates with GBM on the
   advertised device with the advertised modifiers and maps linear buffers (or re-captures via shm
   to compare). Also: `grim` (ext-image-copy-capture since 1.5) screenshots, `lswt`/`wayland-info`
   for the toplevel list, a Flatpak `wayland-info` to verify hidden globals, HDR output captured
   (probe PNG must look SDR), rotated output, fractional scale 1.5, fullscreen game with direct
   scanout still scanning out (`RUST_LOG=skarn=debug` plane stats) while captured.

---

## 18. Work packages (ordered)

Each package lists files, dependencies and how it is verified. CAP-01..05 can start in parallel.

| Id | Title | Files | Depends on | Test |
|---|---|---|---|---|
| CAP-01 | Growable frame-slot ring | `src/render/mod.rs`, `src/render/frame.rs`, `src/render/selftest.rs` | — | unit test `pick_free_slot`; selftest 32 back-to-back frames; existing selftest + normal session unchanged |
| CAP-02 | Offscreen textures (`Offscreen`/`Bind<VulkanTexture>`, `TargetBacking`, barriers, ExportMem for texture targets) | `src/render/{texture,offscreen(new),mod,frame,export,format,selftest}.rs` | — | selftest cases §17.3 |
| CAP-03 | Async readback with sync_file | `src/render/{export,texture,mod,selftest}.rs` | CAP-02 | selftest: fd polls readable, pixels match, no timeline wait in `map_texture` |
| CAP-04 | Scene refactor: `output_elements_at` with explicit scale, `capture_pointer_elements` | `src/backend/render_elements.rs`, `src/capture/scene.rs` (pointer helper only) | — | `cargo test`; visual no-change run |
| CAP-05 | Client roles, wp_security_context_v1, `[capture]` config, policy module, `CaptureState` skeleton + `mod capture` | `src/state.rs`, `src/main.rs`, `src/config/mod.rs`, `config.example.toml`, `src/capture/{mod,policy}.rs` | — | policy/config unit tests; Flatpak client connects through a security context (log shows `Sandboxed`) |
| CAP-06 | ext-foreign-toplevel-list integration | `src/capture/toplevels.rs`, `src/capture/mod.rs`, `src/state.rs`, `src/shell.rs`, `src/xwayland.rs`, `src/backend/mod.rs` (capture pass call) | CAP-05 | unit test of the listing predicate/sync against a mock window model; `lswt` shows xdg + X11 windows, titles update, closed on exit, none before the first buffer |
| CAP-07 | Capture sources + both managers + `init_source`/`create_source` | `src/capture/source.rs`, `src/capture/mod.rs`, `src/state.rs` (delegates) | CAP-06 | harness: sources from live/destroyed outputs and handles |
| CAP-08 | ext-image-copy-capture protocol layer (sessions, constraints, frame state machine, errors, `CaptureHandler`, render-side API; frames fail `unknown` until CAP-09) + protocol harness | `src/capture/{protocol,session,geometry,tests}.rs`, `Cargo.toml` (dev-deps) | CAP-07 | harness cases §17.2; geometry unit tests |
| CAP-09 | Output capture rendering: `ScenePipeline`/`DamageHistory`/`DamageInjector`/`PaintElement`, dma-buf + shm paths, fence watching, completion, output hook, stale/urgent scheduling, render-device registration, output removal | `src/capture/{pipeline,render,scene,mod}.rs`, `src/backend/surface.rs`, `src/backend/device.rs` | CAP-01..04, CAP-08 | `DamageHistory` unit tests; grim screenshot of each output (HDR, rotated, 1.5 scale); capture-probe dma-buf stream of 600 frames: damage minimal when idle, full on first frame, latency < 1 frame |
| CAP-10 | `capture-probe` dev tool | `examples/capture-probe.rs`, `Cargo.toml` (dev-deps) | CAP-08 (runs fully after CAP-09) | builds with `cargo build --examples`; used by CAP-09/11/12/14 |
| CAP-11 | Toplevel capture: element builder (+X11 companions), capture pass rendering, frame callbacks for hidden windows, resize fit/debounce, scale selection | `src/capture/{scene,render,mod,geometry}.rs`, `src/state.rs` (commit → `client_committed`) | CAP-09 | capture-probe `--toplevel`: occluded window keeps streaming at consumer rate; interactive resize → letterboxed then one constraints change; close → `stopped`; X11 app menus visible |
| CAP-12 | Workspace source: mirrors, composition, first-frame wait; wire `skarn_portal_v1.create_workspace_source` (with the protocol designer) | `src/capture/{views,render,source,scene}.rs` | CAP-09 (+ protocol crate for end-to-end) | geometry unit tests; debug bind action `{ debug-capture = "workspace" }` writes a PNG of a workspace capture render (two outputs, different scales, gap black); end-to-end via capture-probe `--workspace` once skarn-protocols exists |
| CAP-13 | Thumbnails API + 2:1 downscale + `SKARN_DEBUG_THUMBNAILS` overlay + `Thumbnail` element variant | `src/capture/{views,mod}.rs`, `src/backend/render_elements.rs`, `src/backend/surface.rs` | CAP-02, CAP-09, CAP-11, CAP-12 | `SKARN_DEBUG_THUMBNAILS=1`: live thumbnails of all outputs/windows at ≤15 fps, the strip itself never appears inside an output thumbnail, HDR output shows them correctly |
| CAP-14 | Cursor sessions (Metadata) | `src/capture/{cursor,protocol,render,mod}.rs` | CAP-03, CAP-09 | harness: `duplicate_session`, enter/leave ordering; capture-probe `--cursor`: positions follow the pointer, hotspot changes with the shape, animated cursor frames, hidden cursor → leave |
| CAP-15 | Documentation | `docs/ARCHITECTURE.md`, `README.md`, `config.example.toml` | all | review |

---

## 19. Risks

* Refactoring `VulkanTarget` and the frame barriers touches the display hot path; a mistake there
  breaks every frame. Mitigation: selftest coverage before merge, dma-buf path code unchanged
  except for the accessor indirection.
* The probe/painter scheme depends on Smithay 0.7's `OutputDamageTracker` internals (age-1
  semantics, early return without state change on empty damage — `damage/mod.rs:690-730`). A
  Smithay upgrade must re-verify it (pinned by harness/unit tests on `DamageHistory` and a selftest
  that renders two frames with a static scene and expects no second render).
* shm streaming at 4K costs several ms of main-thread `memcpy` per frame; only acceptable for
  screenshots and small regions. The portal must use dma-buf.
* HDR→SDR is a clip at reference white, not tone mapping: HDR games/videos look clipped in
  streams.
* Hidden-window streaming relies on explicit frame callbacks; toolkits that stop drawing when
  `Suspended` (minimized) freeze the stream.
* X11 menu inclusion by matching `_NET_WM_PID` can include unrelated override-redirect windows of
  the same process or miss menus of multi-process apps.
* Staging protocol churn: ext-image-copy-capture is "testing phase"; new versions may add fields
  (we only advertise v1).
* Default policy "unsandboxed" allows silent screen capture by any unsandboxed process (by
  design; documented; "portal" available).
* Growing the slot ring and extra passes raise VRAM/descriptor usage while many captures and
  thumbnails are active (bounded: 16 slots).
* Thumbnails still alias somewhat for very large sources (5:1 sampling into the 2× view).

---

## 20. Questions for the user

1. Direct capture by ordinary (unsandboxed) clients such as grim: allow by default
   (`clients = "unsandboxed"`, my recommendation) or portal-only by default?
2. Window sharing: client area only (recommended, no Skarn titlebar/border) or include Skarn's
   decorations?
3. "Whole workspace" resolution: largest output scale capped at 8192 px per side (recommended,
   sharpest) or plain logical size (scale 1, smaller streams)?
4. Should Skarn show a small "screen is being shared" indicator while any capture session is
   active (UI designer would draw it from `CaptureState::active_sessions()`)?
5. Sharing a minimized window: accept a frozen last frame (recommended), or keep captured windows
   un-suspended while minimized so they keep rendering?

---

## Appendix A — Event sequences

Output, dma-buf, paint cursors, first two frames:

```
C: ext_output_image_capture_source_manager_v1.create_source(src, wl_output DP-1)
C: ext_image_copy_capture_manager_v1.create_session(s, src, paint_cursors)
S: s.buffer_size(3840, 2160); s.shm_format(xrgb8888) ×4 formats; s.dmabuf_device(<dev_t renderD128>);
   s.dmabuf_format(XR24, [LINEAR, 0x0300000000606010..15]) ×4 fourccs; s.done
C: s.create_frame(f1); f1.attach_buffer(b0); f1.damage_buffer(0,0,3840,2160); f1.capture
   → urgent → schedule_repaint_output(DP-1) → render_surface → hook: probe = full → paint into b0
S: (after the render fence) f1.transform(normal); f1.damage(0,0,3840,2160); f1.presentation_time(..); f1.ready
C: f1.destroy; s.create_frame(f2); f2.attach_buffer(b1); f2.damage_buffer(0,0,3840,2160); f2.capture
   (nothing changes → f2 pending; pointer moves → repaint → probe = old+new cursor rects → injector covers
    b1's missing history (b1 never filled: full) → paint)
S: f2.transform(normal); f2.damage(<cursor rects>); f2.presentation_time; f2.ready
```

Toplevel window closed while a frame is pending:

```
S: ext_foreign_toplevel_handle_v1.closed
S: s.stopped
S: f.failed(stopped)
```

## Appendix B — Contract for the portal (client side)

* Bind `ext_foreign_toplevel_list_v1`, `ext_output_image_capture_source_manager_v1`,
  `ext_foreign_toplevel_image_capture_source_manager_v1`, `ext_image_copy_capture_manager_v1`
  (always visible to the portal).
* Allocate buffers of exactly `buffer_size`, on the `dmabuf_device` node, with one of the listed
  fourcc/modifier pairs (intersected with the PipeWire consumer's list). **Never send
  `DRM_FORMAT_MOD_INVALID`**: NVIDIA's GBM reports `Invalid` for linear allocations
  (docs/ARCHITECTURE.md "two traps"); pass `DRM_FORMAT_MOD_LINEAR` in `zwp_linux_buffer_params_v1`
  instead (Skarn's linux-dmabuf global does not advertise `Invalid`).
* Send `damage_buffer` for the whole buffer the first time a buffer is used, afterwards only what
  the consumer may have modified (usually nothing): Skarn tracks per-buffer staleness itself.
* Re-allocate on a new constraints batch or `failed(buffer_constraints)`; treat `stopped` as the
  end of the stream (close the PipeWire stream/portal session).
* Pace `capture` requests to the negotiated framerate; use `presentation_time` for PTS.
* Cursor modes: Hidden → `options = 0`; Embedded → `paint_cursors`; Metadata → `options = 0` plus a
  cursor session on the same source (`position`/`hotspot` events, ARGB8888 shm cursor frames).
* Workspace: `skarn_portal_v1.create_workspace_source` → an ordinary source object.
