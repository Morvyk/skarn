# 03 — `xdg-desktop-portal-skarn`: the portal daemon (`portal/` crate)

Implementation-ready design for the backend daemon that implements
`org.freedesktop.impl.portal.{ScreenCast,GlobalShortcuts,FileChooser}` for Skarn. It is written
inside the architecture that has already been decided: a Cargo workspace, capture through
`ext-image-capture-source-v1` + `ext-image-copy-capture-v1`, the private `skarn_portal_v1`
protocol, a compositor-drawn picker and shortcut dialog, an iced file chooser, and PipeWire only
in the portal. The two changes I propose to that architecture are small, and §3.4 and §11.2 flag
them.

Everything under "verified" was checked against real sources:

* **xdg-desktop-portal:** tag 1.22.1, cloned from GitHub.
* **xdg-desktop-portal-wlr (xdpw), -hyprland (xdph) and -cosmic (xdpc):** current `main`.
* **Crates:** pipewire 0.10.1, libspa 0.10.1, zbus 5.19.0, zvariant 5.15, wayland-client 0.31.15,
  wayland-protocols 0.32.13, calloop 0.14.4, calloop-wayland-source 0.4.1 and gbm 0.18.0. I
  compiled and ran a probe against these crates on this machine, and a GBM allocation probe ran on
  the RTX 5090.

Skarn file:line references are to the current working tree.

---

## 0. Summary of decisions

| # | Decision |
|---|----------|
| D1 | The daemon has two threads. The **D-Bus thread** runs a tokio current-thread runtime with zbus 5 and owns all D-Bus objects, session bookkeeping, file chooser child processes and persistence files. The **media thread** runs a calloop 0.14 loop that owns the Wayland connection (inherited `WAYLAND_SOCKET`), every Wayland protocol object, the PipeWire loop (its epoll fd is a calloop source), the capture engine, GBM devices and all PipeWire streams. The two threads talk over a calloop channel (commands) and a tokio mpsc channel (events). No locks are shared. |
| D2 | Skarn spawns the daemon, so no D-Bus activation file or systemd unit is shipped. After it owns `org.freedesktop.impl.portal.desktop.skarn`, the daemon exports the activation environment itself and restarts an `xdg-desktop-portal` that started before it. That frontend would otherwise show `version = 0` for its whole lifetime (§1.1 F3). |
| D3 | ScreenCast advertises `AvailableSourceTypes = MONITOR\|WINDOW` (3). VIRTUAL is not advertised. **The workspace ("all monitors") is a MONITOR stream** (`source_type = 1`) whose `position` and `size` are the logical bounding box of all outputs. `version = 6`, because we return `pipewire-serial`, which xdpw reads from the stream properties and which I verified works. v5 semantics (`persist_mode`/`restore_data`, `mapping_id`) are fully implemented. |
| D4 | `AvailableCursorModes = Hidden\|Embedded` (3) at first. **Metadata is worth supporting**: OBS and libwebrtc prefer it, and it avoids producing a full frame whenever only the cursor moves. It is added in a later work package (WP-P10, value 7) on top of `ext_image_copy_capture_cursor_session_v1`. The picker's "Show cursor" toggle overrides the app's request: off gives Hidden, on gives Metadata (if requested and supported) or else Embedded. |
| D5 | restore_data is `("skarn", 1, <a{sv}>)`. Outputs are matched by EDID `(make, model, serial)`, then `(connector, make, model)`, then a unique `(make, model)`. Windows are matched by foreign-toplevel `identifier`, then `app_id` plus exact title, then a unique `app_id`. If any source fails to match, the picker opens with the matched sources preselected. The data also carries the app id and is rejected if it was issued for a different app. |
| D6 | Capture flow: one `ext_image_copy_capture_session_v1` per stream. The stream is a PipeWire **driver** with `ALLOC_BUFFERS`. The portal allocates dmabufs with GBM on the device from `dmabuf_device`, using the **xdpw/PipeWire `DONT_FIXATE` negotiation**: allocate a test buffer from the consumer's modifier list, re-announce the fixated modifier, then set Buffers and Meta. The same fds go to PipeWire and to `zwp_linux_buffer_params_v1.create`. Non-immediate `create` is used because Skarn kills clients whose `create_immed` fails (state.rs:1145-1148). A memfd shm path is the fallback. Buffers track their own damage, and captures are paced by the negotiated `maxFramerate`. |
| D7 | GBM on NVIDIA 610.57 (probed): **LINEAR can only be allocated with empty usage flags**; `RENDERING`, `SCANOUT` or the `LINEAR` flag give EINVAL. Block-linear allocates with `RENDERING`. **XR30 (10-bit) cannot be allocated at all.** The allocator therefore uses a flag ladder `RENDERING` → `empty`, and only announces format/modifier pairs that a cached probe allocation accepts. |
| D8 | GlobalShortcuts `version = 2`. Assignments are stored per app id in `$XDG_CONFIG_HOME/skarn/global-shortcuts.toml`. Skarn's config watcher ignores every file except `config.toml` (watch.rs:48). The consent/assignment dialog is drawn by Skarn and reached through `skarn_portal_v1`. The portal registers one Skarn grab per `(app_id, shortcut_id)` and fans activations out to every session of that app that bound the id. |
| D9 | FileChooser spawns `skarn-file-chooser` once per request. One JSON line goes in on stdin and one JSON line comes back on stdout, both versioned (§10.3). Request.Close sends SIGTERM, then SIGKILL after 1 s. The child gets `PR_SET_PDEATHSIG`. Parenting is done by Skarn: the portal sends the child's PID with the raw `parent_window` string, Skarn resolves `wayland:` (xdg-foreign) and `x11:` handles, and makes the chooser's toplevel a (modal) child. |
| D10 | Defence in depth: impl methods are accepted only from the current owner of `org.freedesktop.portal.Desktop`. This stops host apps from injecting forged `restore_data` straight into the backend. |

---

## 1. Verified facts this design relies on

### 1.1 xdg-desktop-portal 1.22.1 (frontend)

| ID | Fact (file:line in the 1.22.1 source) | Consequence |
|----|----------------------------------------|-------------|
| F1 | Backends are `*.portal` keyfiles in `$XDG_DESKTOP_PORTAL_DIR` (tests only; it replaces every other directory), otherwise `$XDG_DATA_HOME`, `$XDG_DATA_DIRS`, then `${datadir}`, each followed by `/xdg-desktop-portal/portals` (`xdp-portal-config.c:343-385`). `DBusName` must be a valid bus name, and every `Interfaces` entry must start with `org.freedesktop.impl.portal.` (`:177-257`). `UseIn` is deprecated and warns (`:897-915`). | Install `share/xdg-desktop-portal/portals/skarn.portal` without `UseIn`. `/usr/local` works because it is in the default `XDG_DATA_DIRS`. |
| F2 | Routing uses `<desktop>-portals.conf` for each **lowercased** entry of `XDG_CURRENT_DESKTOP`, read from the frontend's own environment at start (`:140-175`, `:467-505`). It searches `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS`, sysconfdir, `$XDG_DATA_HOME`, `$XDG_DATA_DIRS` and datadir in that order (`:520-590`). `[preferred]` holds `default` and per-interface keys; values are `;`-lists and may be `none` or `*` (`:396-455`, `:714-800`). | `XDG_CURRENT_DESKTOP=skarn` + `share/xdg-desktop-portal/skarn-portals.conf`. |
| F3 | Impl proxies are created **once at frontend startup** with `G_DBUS_PROXY_FLAGS_NONE` (`screen-cast.c:1155-1185`, `xdp-context.c:393-410`). The public ScreenCast `version` is copied once as `MIN(impl, 6)` (`screen-cast.c:1138`). `available-cursor-modes` is bound only if impl version ≥ 2 at that moment (`:1144`). GlobalShortcuts uses `MAX(impl,1)` then `MIN(…,2)` (`global-shortcuts.c:821-824`), and ConfigureShortcuts is forwarded only when impl ≥ 2 (`:646`). | **If the frontend starts before our name exists, it publishes version 0 until it restarts.** See §3.4. |
| F4 | UI-bearing impl calls use a `G_MAXINT` D-Bus timeout (`screen-cast.c:1135`, `file-chooser.c:881`, `global-shortcuts.c:818`). | The picker and dialogs have no deadline on our side either. |
| F5 | For each call the frontend creates an impl `Request` proxy **at the same path as `handle`** (`screen-cast.c:616-630`). It calls our `Request.Close` when the app calls Close or its peer disconnects (`xdp-request.c:73-97`, `:202-218`). **If our Close fails (UnknownObject), the error goes back to the app and the frontend request stays exported** (`xdp-request.c:84-91`). | Every method that receives a `handle` exports a Request object at that path first. |
| F6 | The impl `Session` proxy is created at `session_handle` **before** CreateSession is called (`xdp-session.c:334-350`). `Session.Close` is called **synchronously** (`xdp-session.c:199-208`). An impl `Closed` signal makes the frontend close the app's session and emit `Closed` to the app (`:239-246`). | We export the Session object during CreateSession. Close must reply immediately, and teardown runs asynchronously. |
| F7 | SelectSources forwards `types` (only bits 1\|2\|4, `screen-cast.c:412-428`), `multiple`, `cursor_mode` (exactly one bit and advertised, `:431-455`), `persist_mode` (≤2) and `restore_token`. The frontend replaces the token with the stored `restore_data` `(suv)` and **deletes the stored entry on use** (`:482-488`, `:656-661`; `xdp-session-persistence.c:196-266`). | The backend never sees tokens, only data. The data must be returned again from every successful Start. |
| F8 | Start results must contain `streams` (`screen-cast.c:806-823`). The frontend reads each stream's `size` and `pipewire-serial` (`:768-795`). `restore_data` and `persist_mode` are stripped and turned into a token, with effective mode = `MIN(requested, returned)`. **If no `restore_data` is returned, the mode becomes 0** (`xdp-session-persistence.c:330-392`). The data is saved when the session closes (`screen-cast.c:131-144`). | Returning `persist_mode=0` is how "Remember" off is expressed. |
| F9 | `OpenPipeWireRemote` hides every node from the app except the Start node ids (`screen-cast.c:702-760`). | The node id must be the global id of our node, available once the stream reaches `Paused`. |
| F10 | GlobalShortcuts refuses an empty app id (`global-shortcuts.c:254-261`). It listens for impl `Activated`, `Deactivated` and `ShortcutsChanged` and re-emits them to the session owner (`:719-796`). | We emit the signals on `/org/freedesktop/portal/desktop` with the session handle as an argument. |
| F11 | FileChooser option allow-lists: `file-chooser.c:472-479` (OpenFile), `:565-571` (SaveFile) and `:731-737` (SaveFiles). `current_folder`/`current_file` are converted to host paths before forwarding (`:505-518`). Non-`file://` URIs are dropped, and results are registered in the document portal for sandboxed apps (`:110-150`). | We return plain `file://` URIs. |

### 1.2 Reference backends (what I copy and what I avoid)

* **xdpw** (`src/screencast/*.c`) is a complete ext-image-copy-capture client:
  * The EnumFormat with a modifier `Choice(Enum)` and `MANDATORY|DONT_FIXATE` is at
    `pipewire_screencast.c:86-128`. The fixated variant is at `:46-84`, and the Buffers param
    (buffers Range, blocks, dataType flags) at `:25-44`.
  * `param_changed` does the test `gbm_bo_create_with_modifiers2`, re-announces, and falls back
    to the old API and then to shm (`:407-540`). Metas are Header, VideoTransform and VideoDamage
    (16 regions, overflow merged into a bounding box).
  * `add_buffer` fills `spa_data` with `chunk->size = 9` for dmabufs "because clients check size"
    (`:546-600`).
  * `object.serial` is read from the stream properties (`:355-371`).
  * Each buffer accumulates damage (`ext_image_copy.c:171-187`). `ready` enqueues and calls
    `pw_stream_trigger_process` (`:199-219`). On `failed(buffer_constraints)` it waits for new
    constraints (`:221-247`).
  * The PipeWire loop is a `pw_loop` whose fd is polled by the main loop, entered once
    (`core/main.c:106,184,262`; `pipewire_screencast.c:694`).
* **xdpc** (Rust, pipewire-rs + zbus 5):
  * Pod building with `pod::Object`/`PodSerializer`, `find_prop(...).flags().contains(DONT_FIXATE)`
    and `choose_modifier` with `create_buffer_object_with_modifiers2` are in
    `screencast_thread.rs:230-300`, `:330-435`, `:861-1001`.
  * The `SPA_META_Cursor` + bitmap layout struct is at `:73-140`.
  * zbus `Request`/`Session` interfaces with a `(ua{sv})` response type are in `main.rs`.
  * Restore data `("COSMIC",1,v)` is in `screencast.rs`.
  * **Avoided:** xdpc runs one thread and one `pw_main_loop` per stream and **blocks the PipeWire
    loop inside `process` while waiting for the capture** (`block_on(capture_wl_buffer)`, `:524`).
    Since a capture "may wait an indefinite amount of time for the source content to change", we
    use an event-driven engine instead.
* **xdph:**
  * Restore data is `("hyprland", 3, a{sv})` with `output`, `windowClass`, `withCursor` and
    `timeIssued` (`Screencopy.cpp:39-41,160-190`).
  * The shortcut activation time is built from `tv_sec_hi/lo` (`GlobalShortcuts.cpp:7`), and
    `trigger_description` is empty (`:121,149`).

### 1.3 Crate APIs (compiled and run in a probe)

* **pipewire 0.10.1:**
  * Core objects: `pw::init()`; `pw::loop_::LoopRc::new(None)`; `ContextRc::new(&loop_rc, None)`
    (`IsLoopRc` is implemented for `LoopRc`, `MainLoopRc` and `ThreadLoopRc`);
    `context.connect_rc(None) -> CoreRc`; `StreamRc::new(core, name, properties!{..})`.
  * Listener builder:
    `stream.add_local_listener_with_user_data(D).state_changed(|&Stream,&mut D,StreamState,StreamState|).param_changed(|&Stream,&mut D,u32,Option<&Pod>|).add_buffer(|&Stream,&mut D,*mut pw_buffer|).remove_buffer(..).process(|&Stream,&mut D|).register()`.
  * Stream calls: `stream.connect(Direction::Output, None, StreamFlags::DRIVER|ALLOC_BUFFERS, &mut [&Pod])`,
    `update_params(&mut [&Pod])`, `unsafe dequeue_raw_buffer()`/`queue_raw_buffer()`,
    `trigger_process()`, `node_id()`, `properties().get("object.serial")`.
  * The probe saw `Paused`, node 93, serial `Some("4344")`.
  * Loop driving: `Loop::fd() -> BorrowedFd` (an epoll fd), `unsafe enter()/leave()/iterate_unguarded(Timeout)`,
    `Timeout::{None,Finite,Infinite}`.
* **libspa 0.10.1:**
  * `pod::{Object, Property{key,flags,value}, Value, ChoiceValue::Long, PropertyFlags::{MANDATORY,DONT_FIXATE}}`.
    `DONT_FIXATE` needs the `v0_3_33` feature, so the manifest uses pipewire feature `v0_3_49`.
  * `pod::serialize::PodSerializer::serialize(Cursor, &Value)`, `Pod::from_bytes`,
    `Pod::as_object()?.find_prop(Id(key))` → `PodProp::{flags(), value()}`,
    `pod::deserialize::PodDeserializer::deserialize_from::<Value>`.
  * `param::video::VideoInfoRaw::{parse, format, modifier, size, max_framerate}`.
  * `spa::sys::*` constants: `SPA_FORMAT_VIDEO_*`, `SPA_PARAM_BUFFERS_*`, `SPA_PARAM_META_*`, `SPA_META_*`
    (the system headers have `Header, VideoCrop, VideoDamage, Bitmap, Cursor, Busy, VideoTransform, SyncTimeline`),
    `SPA_DATA_{DmaBuf,MemFd}`, `SPA_VIDEO_FORMAT_{BGRx,BGRA,RGBx,RGBA,xRGB_210LE,...}`.
* **zbus 5.19:**
  * `#[zbus::interface(name = "...")]`. Method calls are **spawned as one task per call** by
    default (`object_server/mod.rs:395-446`, macro `spawn` defaults to true), so a Start waiting on
    the picker blocks nothing else.
  * Method attributes: `#[zbus(out_args("response","results"))]`,
    `#[zbus(property(emits_changed_signal = "const"), name = "version")]`, and argument attributes
    `#[zbus(header)]`, `#[zbus(connection)]`, `#[zbus(object_server)]`, `#[zbus(signal_emitter)]`.
    Signals are declared as `#[zbus(signal)] async fn activated(emitter: &SignalEmitter<'_>, …)`.
  * Bus helpers: `Connection::request_name_with_flags(name, BitFlags<RequestNameFlags>)`;
    `fdo::DBusProxy::{get_name_owner, get_connection_unix_process_id, update_activation_environment}`.
  * `zvariant::{SerializeDict, DeserializeDict, Type, OwnedValue, Structure}` exist in zvariant 5.15.
* **wayland-client 0.31.15:** `Connection::connect_to_env()` takes `WAYLAND_SOCKET`, **calls
  `env::remove_var("WAYLAND_SOCKET")`** and sets CLOEXEC (`conn.rs:46-67`). It must therefore run
  before any thread exists. Also used: `globals::registry_queue_init` and the
  `event_created_child!` macro for `zwp_linux_buffer_params_v1.created`.
* **wayland-protocols 0.32.13** (features `client`, `staging`, `unstable`):
  * `ext::image_copy_capture::v1::client`, `ext::image_capture_source::v1::client` and
    `ext::foreign_toplevel_list::v1::client`.
  * `wp::linux_dmabuf::zv1::client` and `xdg::xdg_output::zv1::client`.
* **calloop:** 0.14.4, the same version as Skarn's `Cargo.lock`. Used from it:
  `calloop::channel::channel()` and `generic::Generic`.
  **calloop-wayland-source:** 0.4.1, `WaylandSource::new(conn, queue).insert(handle)`.
* **gbm 0.18** (`default-features = false`, so there is no wayland-server import dependency):
  `Device::new(File)`, `create_buffer_object_with_modifiers2::<()>(w, h, Format, impl Iterator<Item=Modifier>, BufferObjectFlags)`,
  `format_modifier_plane_count`, `BufferObject::{modifier, plane_count, fd_for_plane, offset, stride_for_plane}`.
* **ashpd 0.13.13** (a client library on zbus ≥5.13, features `screencast`, `global_shortcuts`,
  `file_chooser`) is used **only as a dev-dependency** for test clients. Its `backend` feature does
  not cover GlobalShortcuts, sender checks or restore data, so it is not used for the daemon.

### 1.4 GBM probe on the target machine (renderD128, backend `nvidia`, 1920×1080)

| Allocation | Result |
|------------|--------|
| `[LINEAR]` + `RENDERING` / `RENDERING\|SCANOUT` / `LINEAR` flag | **EINVAL** |
| `[LINEAR]` + `empty()` | ok, modifier `LINEAR`, stride 7680 |
| block-linear list (`0x0300000000606010..15`) + `RENDERING` or `empty` | ok, modifier `0x0300000000606014`, 1 plane |
| block-linear + LINEAR mixed, either order | ok, modifier `0x0300000000606014` |
| `create_buffer_object(RENDERING)` (no modifier list) | ok, modifier `0x03000000_00E08014`: not in any advertised list, so **never use the implicit API** |
| `XRGB2101010`, any combination | **EINVAL**: no 10-bit dmabufs on this driver |

This adds to the traps in `docs/ARCHITECTURE.md` ("Two traps found by that probe"). There,
`[LINEAR]` + `RENDERING|SCANOUT` returned modifier `Invalid`; on 610.57 it now returns EINVAL. The
allocator treats a returned `Invalid` as LINEAR when LINEAR was the only candidate, and never
announces `Invalid`.

---

## 2. Architecture overview

```
                        session bus                                   Skarn (Wayland server)
 xdg-desktop-portal ─── org.freedesktop.impl.portal.desktop.skarn ──┐        ▲
   (frontend)                                                       │        │ WAYLAND_SOCKET (privileged client)
                                                                    ▼        │
 ┌──────────────────────── xdg-desktop-portal-skarn ─────────────────────────┴──────────────┐
 │ D-Bus thread (tokio current_thread)          │ media thread (calloop EventLoop<MediaState>)│
 │  zbus Connection + ObjectServer              │  WaylandSource(conn, queue)                 │
 │   /org/freedesktop/portal/desktop:           │   wl_output+xdg_output, wl_shm, dmabuf v4,  │
 │     ScreenCast, GlobalShortcuts, FileChooser │   ext capture source mgrs, copy-capture mgr,│
 │   Request objects (per call)                 │   ext_foreign_toplevel_list, wl_seat,       │
 │   Session objects (per session)              │   skarn_portal_manager_v1                   │
 │  SessionTable, ShortcutStore, chooser child  │  PipeWire LoopRc fd  → Generic source       │
 │  processes (tokio::process)                  │   ContextRc/CoreRc, StreamRc per cast       │
 │  session_env (activation env, x-d-p restart) │  CaptureEngine (casts), GbmDevices          │
 │                                              │  Picker / dialogs / shortcut grabs proxies  │
 │   MediaHandle ──calloop::channel<MediaCommand>──────────▶                                  │
 │   ◀──────────tokio::mpsc::UnboundedSender<MediaEvent>── │                                  │
 └──────────────────────────────────────────────┴────────────────────────────────────────────┘
          │ spawn per FileChooser request (JSON on stdin/stdout)
          ▼
   skarn-file-chooser (iced, ordinary Wayland client via WAYLAND_DISPLAY)
```

Why two threads and not one or three:

* zbus needs an async executor. calloop could host one, but tokio is what zbus's `tokio` feature
  and `tokio::process` want.
* Wayland, PipeWire and GBM objects must live together. In `add_buffer` we allocate a GBM bo, hand
  its fds to PipeWire and create the `wl_buffer` in the same callback. In the Wayland `ready`
  handler we queue the PipeWire buffer. One thread means no cross-thread buffer handoff and no
  locking, which is the xdpw model.
* PipeWire already runs its own realtime data thread internally. We only drive its main loop.

---

## 3. Process lifecycle

### 3.1 Spawn contract with Skarn (what I need; the compositor designer implements it)

* **Binary:** Skarn looks for `$SKARN_PORTAL` (dev override), then
  `<dir of current_exe>/xdg-desktop-portal-skarn` (a dev tree), then
  `$(SKARN_LIBEXECDIR)/xdg-desktop-portal-skarn`, which is baked in at build time (default
  `/usr/lib`).
* **When:** after the outputs exist and XWayland has been started, i.e. between
  `state.start_xwayland()` and the `[general] startup` loop (`src/backend/mod.rs:252-261`).
  `startup` commands should wait for the portal's `skarn_portal_manager_v1.ready` request, or for
  2 s at most, so an autostarted app never races the portal (see F3).
* **Socket:** `UnixStream::pair()`. One end goes to `display_handle.insert_client(stream,
  Arc::new(ClientState { privileged: true, .. }))`; `ClientState` is at `src/state.rs:97-101`. The
  other end is passed with CLOEXEC cleared as `WAYLAND_SOCKET=<fd>`.
* **Environment:** Skarn's environment, plus `WAYLAND_DISPLAY` (already exported at
  `state.rs:460`), `XDG_CURRENT_DESKTOP=skarn`, `XDG_SESSION_TYPE=wayland`, and `DISPLAY` when
  XWayland is ready (`child_env`, `config/mod.rs:617-623`).
* **Stdio:** stdin `/dev/null`. stdout `/dev/null`. stderr inherited, i.e. Skarn's captured stderr
  pipe (`main.rs:90-126`), so panics and C-library output from the portal land in Skarn's log.
  Own process group (as `spawn_command` does, `config/mod.rs:541-548`).
* **Restart:** modelled on XWayland (`xwayland.rs:57-58, 646-656`):
  * exit status 0, or 3 (name owned by another instance), is not restarted;
  * a non-zero exit or death by signal is restarted, at most 5 times per 60 s, with a 1 s delay.
  * Killing the portal (`pkill -f xdg-desktop-portal-skarn`) after `cargo build` is therefore the
    dev loop.

### 3.2 Startup sequence (`portal/src/main.rs`)

1. Parse CLI (§3.7). Initialise logging (§13). Install the panic hook, which logs through
   tracing like `main.rs:50-56`.
2. **Before creating any thread:** call `wayland_client::Connection::connect_to_env()`, which
   consumes `WAYLAND_SOCKET`.
   * If `WAYLAND_SOCKET` is absent and `--dev` is not given, exit 1 with "must be started by
     Skarn".
   * With `--dev`, connect through `WAYLAND_DISPLAY`. The client is unprivileged; this is for
     development under `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` (see §11.2).
3. `registry_queue_init`, then one roundtrip. Bind the globals in §8.1. For each `wl_output`,
   request `get_output_identity`. Roundtrip again, so outputs (name, geometry, mode, xdg-output
   logical geometry, identity) and the initial `ext_foreign_toplevel_list_v1` toplevels
   (`identifier`, `app_id`, `title`, `done`) are complete.
4. Compute `Capabilities`:
   * `source_types`: MONITOR if the output source manager and the copy-capture manager exist,
     plus WINDOW if the foreign-toplevel source manager exists;
   * `cursor_modes`: 3, or 7 once WP-P10 lands and cursor sessions are supported;
   * `has_picker`, `has_shortcuts`, `has_dialog_parent`: whether `skarn_portal_manager_v1` is
     present.
5. `pw::init()`. Spawn the **media thread**, moving the `Connection` and `EventQueue` into it.
   It creates the `LoopRc`, calls `enter()` once, and connects the PipeWire context lazily on the
   first cast (§8.8).
6. Build a tokio current-thread runtime (`enable_all`) and run `dbus_main()`:
   1. `zbus::connection::Builder::session()?.build().await`. Serve `ScreenCast`, `GlobalShortcuts`
      and `FileChooser` at `/org/freedesktop/portal/desktop` **before** requesting the name.
   2. `request_name_with_flags("org.freedesktop.impl.portal.desktop.skarn", DoNotQueue)`. On
      `Exists`, retry 5 times at 500 ms intervals (a dying previous instance), then exit 3.
   3. Emit `Closed` for stale sessions left by a crashed previous instance (§13.3).
   4. Session integration (§3.4).
   5. Send `MediaCommand::Ready`, which becomes `skarn_portal_manager_v1.ready()`.
   6. Start the sender-owner watcher (§6.4), then run until shutdown (§3.6).

### 3.3 D-Bus name

The name is `org.freedesktop.impl.portal.desktop.skarn`. The flags are `DoNotQueue` only, with **no
`AllowReplacement`**, so that another session process cannot steal the calls (see §12). On
`NameLost` (should never happen), shut down gracefully and exit 0.

### 3.4 Session integration (deviation D2: small, flagged)

The decided architecture says Skarn exports `WAYLAND_DISPLAY`/`XDG_CURRENT_DESKTOP` to systemd and
D-Bus activation. The portal must restart a stale frontend **after** its own name exists and
**after** the environment is exported, so the steps have to be ordered. Skarn has no D-Bus client,
while the portal already holds a zbus connection. **I propose the portal performs the export.**
Skarn only puts the variables in the portal's environment. If the compositor design keeps a
Skarn-side export (spawning `dbus-update-activation-environment --systemd …`), it must finish
before the portal is spawned. The portal's export is idempotent either way.

`portal/src/session_env.rs`:

1. **Export.** Collect `WAYLAND_DISPLAY`, `XDG_CURRENT_DESKTOP`, `XDG_SESSION_TYPE` and `DISPLAY`
   (if set) from our environment.
   * `fdo::DBusProxy::update_activation_environment(map)`: for services the bus activates
     directly.
   * `org.freedesktop.systemd1.Manager.SetEnvironment(as ["K=V", …])`: for `SystemdService=`
     activation, which covers x-d-p and x-d-p-gtk. It goes through a
     `#[zbus::proxy(interface = "org.freedesktop.systemd1.Manager", default_service = "org.freedesktop.systemd1", default_path = "/org/freedesktop/systemd1")]`
     trait with `set_environment`, `try_restart_unit` and `get_unit_by_pid`.
   * If systemd is missing, log a warning and continue.
2. **Stale frontend.** Record `t_claim` = CLOCK_BOOTTIME at name acquisition. For each of
   `org.freedesktop.portal.Desktop` (unit `xdg-desktop-portal.service`) and
   `org.freedesktop.impl.portal.desktop.gtk` (unit `xdg-desktop-portal-gtk.service`):
   1. `get_connection_unix_process_id(name)`. If there is no owner, do nothing (it will start
      later with the right environment).
   2. Read `/proc/<pid>/stat` field 22 (starttime, clock ticks since boot, via
      `sysconf(_SC_CLK_TCK)`) and `/proc/<pid>/environ`.
   3. The process is **stale** if it started before `t_claim`, or its `XDG_CURRENT_DESKTOP` does
      not contain `skarn` (case-insensitive), or its `WAYLAND_DISPLAY` differs from ours.
   4. If stale: `GetUnitByPID(pid)`, and if its `Id` matches the expected unit,
      `TryRestartUnit(unit, "replace")`. Otherwise log a warning:
      "xdg-desktop-portal (pid N) was started without Skarn's environment; restart it". **Never
      kill processes we cannot restart through systemd.**
   5. `SKARN_PORTAL_NO_XDP_RESTART=1` disables this step.
   6. A restarted x-d-p reads `XDG_CURRENT_DESKTOP=skarn` and finds our name owned.

Known limitation: two graphical sessions of the same user share one systemd user manager, so the
restart retargets the other session's frontend too. This is documented in the README; see the
questions for the user.

### 3.5 Readiness

`skarn_portal_manager_v1.ready` is sent after step 3.2.6.5. Skarn may use it to release the
deferred `startup` commands. The portal itself needs nothing back.

### 3.6 Shutdown, exit codes, restart semantics

Shutdown is triggered by:

* **the Wayland connection closing** (the media thread sends `MediaEvent::Fatal`): Skarn exited or
  dropped us;
* SIGTERM or SIGINT (`tokio::signal::unix`);
* `NameLost`.

The sequence:

1. For every open session, emit `Session.Closed` and remove the object (§6.3).
2. `MediaCommand::Shutdown`. The media thread disconnects and drops all streams, destroys all
   Wayland objects, leaves the PipeWire loop and exits its loop.
3. SIGTERM any file chooser children (they also have `PDEATHSIG`).
4. Delete the runtime session file (§13.3).
5. Exit.

| Exit code | Meaning | Skarn restarts? |
|-----------|---------|-----------------|
| 0 | Normal: Wayland gone, name lost, signal | no (Skarn is usually exiting anyway) |
| 1 | Fatal init error (no `WAYLAND_SOCKET`, Wayland connect failed, panic) | yes (bounded) |
| 2 | No session bus | no |
| 3 | Name already owned by a live instance | no |

### 3.7 CLI (`portal/src/cli.rs`, hand-rolled like Skarn's `main.rs`)

```
xdg-desktop-portal-skarn                  normal run (WAYLAND_SOCKET required)
  --dev                                   connect through WAYLAND_DISPLAY (unprivileged; testing)
  --allow-any-sender                      skip the frontend-sender check (tests on a private bus)
  --version | --help
xdg-desktop-portal-skarn debug model      print outputs (identity, logical geometry, refresh) and toplevels, exit
xdg-desktop-portal-skarn debug capture (--output NAME | --workspace | --window APP_ID) [--frames N] [--out FILE.ppm] [--cursor]
                                          capture N frames into shm and write the last one (no D-Bus, no PipeWire)
xdg-desktop-portal-skarn debug stream  (--output NAME | --workspace | --window APP_ID) [--cursor hidden|embedded|metadata]
                                          publish a PipeWire stream, print its node id, run until Ctrl-C
```

The `debug` subcommands need capture access. They only work when started by Skarn, e.g. from a
bind, or with `--dev` under `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`. They exist so the capture engine
and the PipeWire layer can be tested without the D-Bus layer (WP-P5, WP-P6).

Environment knobs:

| Variable | Effect |
|----------|--------|
| `RUST_LOG` | tracing filter (default `info,xdg_desktop_portal_skarn=debug`) |
| `SKARN_PORTAL_FORCE_SHM=1` | never announce dmabuf formats |
| `SKARN_PORTAL_MAX_FPS=N` | cap the announced `maxFramerate` (default: output refresh, capped at 240) |
| `SKARN_PORTAL_NO_METADATA=1` | do not advertise Metadata cursor mode |
| `SKARN_PORTAL_NO_XDP_RESTART=1` | skip §3.4 step 2 |
| `SKARN_FILE_CHOOSER=/abs/path` | file chooser binary override |
| `SKARN_PORTAL_LOG_STDERR=1` | also log to stderr when stderr is not a TTY |

---

## 4. Crate layout and dependencies

```
portal/
  Cargo.toml
  build.rs                      bakes SKARN_LIBEXECDIR (default /usr/lib) for the chooser path
  src/
    main.rs                     startup/shutdown (§3), runtime construction
    cli.rs                      argument parsing (§3.7)
    logging.rs                  stderr (TTY only) + journald ("xdg-desktop-portal-skarn") + daily file
    paths.rs                    XDG dirs, runtime dir, chooser binary lookup
    session_env.rs              activation environment + stale frontend restart (§3.4)
    runtime_state.rs            $XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions (§13.3)
    dbus/
      mod.rs                    PortalCore (Arc): media handle, capabilities, session table, flags
      request.rs                RequestObject (org.freedesktop.impl.portal.Request) + RequestGuard
      session.rs                SessionObject (org.freedesktop.impl.portal.Session), SessionTable
      sender.rs                 frontend-owner watcher and check (§6.4)
      options.rs                lenient a{sv} readers, response helpers
    screencast/
      mod.rs                    ScreenCastIface (zbus interface)
      session.rs                ScreenCastSession state machine (§7.1)
      start.rs                  Start flow: restore → picker → casts → results
      restore.rs                restore_data codec + validation (§7.9)
    shortcuts/
      mod.rs                    GlobalShortcutsIface
      store.rs                  global-shortcuts.toml (§9.4)
      trigger.rs                XDG shortcut trigger <-> Skarn chord conversion (§9.3)
      registry.rs               (app_id, shortcut_id) -> registration, fan-out to sessions
    file_chooser/
      mod.rs                    FileChooserIface
      convert.rs                a{sv} options -> IPC request; IPC response -> results (validation)
      child.rs                  spawn / write / read / kill of skarn-file-chooser
    media/
      mod.rs                    media thread entry, MediaState, command dispatch
      api.rs                    MediaCommand / MediaEvent / MediaHandle / shared value types (§5.2)
      wayland.rs                registry, globals, Dispatch impls for core/output/xdg-output/toplevels
      model.rs                  OutputInfo, ToplevelInfo, Model (+ unit-testable queries)
      skarn_portal.rs           skarn_portal_v1 client: identity, picker, dialogs, shortcut grabs
      restore_match.rs          PersistedSource -> SourceRef matching (§7.9.3), pure functions
    capture/
      mod.rs                    CaptureEngine, Cast, per-cast state machine (§8.2)
      constraints.rs            session constraint batching (buffer_size/shm/dmabuf/done)
      frame.rs                  frame requests, damage, timestamps, failures
      buffers.rs                BufferSlot (shm or dmabuf), per-buffer damage
      dmabuf.rs                 GbmDevices (dev_t -> render node), alloc ladder, probe cache (§8.5)
      shm.rs                    memfd + wl_shm_pool buffers
      pacing.rs                 max-framerate pacing and renegotiation throttling
      cursor.rs                 Metadata mode (WP-P10)
    pipewire/
      mod.rs                    PwContext (LoopRc, ContextRc, CoreRc, reconnect)
      stream.rs                 CastStream: StreamRc + listener + callbacks
      params.rs                 EnumFormat / fixated format / Buffers / Meta pod builders
      formats.rs                DRM fourcc <-> SPA video format <-> wl_shm format table
      meta.rs                   Header / VideoDamage / VideoTransform / Cursor writers
  examples/                     ashpd-based test clients (dev-dependency only)
    screencast.rs  shortcuts.rs  file_chooser.rs
  tests/
    common/mod.rs               private dbus-daemon harness + fake media thread
    dbus_core.rs  screencast.rs  shortcuts.rs  file_chooser.rs
data/
  skarn.portal  skarn-portals.conf  skarn.desktop (wayland-sessions)
Makefile
```

`portal/Cargo.toml`:

```toml
[package]
name = "xdg-desktop-portal-skarn"
version = "0.1.0"
edition = "2024"
rust-version = "1.87"
license = "GPL-3.0-or-later"
description = "xdg-desktop-portal backend for the Skarn compositor"

[[bin]]
name = "xdg-desktop-portal-skarn"
path = "src/main.rs"

[dependencies]
skarn-protocols = { path = "../protocols", features = ["client", "file-chooser-ipc"] }
zbus = { version = "5.19", default-features = false, features = ["tokio"] }
tokio = { version = "1", features = ["rt", "macros", "sync", "time", "process", "io-util", "signal", "fs"] }
tokio-util = "0.7"                         # CancellationToken
pipewire = { version = "0.10.1", features = ["v0_3_49"] }   # DONT_FIXATE needs v0_3_33
wayland-client = "0.31.15"
wayland-protocols = { version = "0.32.13", features = ["client", "staging", "unstable"] }
calloop = "0.14"
calloop-wayland-source = "0.4"
gbm = { version = "0.18", default-features = false }
rustix = { version = "1", features = ["fs", "event", "process", "time", "pipe"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
toml = "1"
url = "2"
thiserror = "2"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
tracing-journald = "0.3"
tracing-appender = "0.2"

[dev-dependencies]
ashpd = { version = "0.13", default-features = false, features = ["tokio", "screencast", "global_shortcuts", "file_chooser"] }
tempfile = "3"
```

The root `Cargo.toml` gains `[workspace] members = ["protocols", "portal", "file-chooser"]`. That
belongs to whoever creates the workspace; WP-P1 adds `portal` if it is missing. The root profiles
(fat LTO, `target-cpu=native`) apply to the portal too. Building needs libclang (present:
`/usr/lib/libclang.so.22`) and libpipewire-0.3 headers (present, 1.6.8).

---

## 5. Threading model and internal interfaces

### 5.1 Threads

| Thread | Owns | Never touches |
|--------|------|---------------|
| main / D-Bus | tokio runtime, zbus `Connection`, all D-Bus objects, `SessionTable`, `ShortcutStore`, `ShortcutRegistry` bookkeeping, chooser `Child`ren, runtime files | Wayland objects, PipeWire, GBM |
| media | Wayland `Connection` + `EventQueue`, all protocol proxies, `Model`, `CaptureEngine`, `PwContext` and every `StreamRc`, `GbmDevices`, picker/dialog/grab proxies | D-Bus |
| PipeWire data thread (internal to libpipewire) | realtime graph | — (we do not set `RT_PROCESS`, so our callbacks run on the media thread) |

### 5.2 Command and event protocol (`media/api.rs`)

```rust
pub type SessionKey = Arc<str>;          // the D-Bus session object path
pub type CastId = u64;                   // allocated by the media thread
pub type OpId = u64;                     // pick / dialog ids allocated by the D-Bus side
pub struct ShortcutKey { pub app_id: Arc<str>, pub shortcut_id: Arc<str> }

pub struct Capabilities { pub source_types: u32, pub cursor_modes: u32,
                          pub picker: bool, pub shortcuts: bool, pub dialog_parent: bool }

#[derive(Clone, Copy)] pub enum CursorMode { Hidden = 1, Embedded = 2, Metadata = 4 }
bitflags! { pub struct SourceTypes: u32 { const MONITOR = 1; const WINDOW = 2; } }

pub enum SourceRef { Output { global: u32 }, Toplevel { identifier: String }, Workspace }

/// What restore_data stores for one source (§7.9.1); also returned by StartCasts.
pub enum PersistedSource {
    Output { connector: String, make: String, model: String, serial: String },
    Window { app_id: String, title: String, identifier: String },
    Workspace,
}

pub struct PickRequest {
    pub app_id: String, pub parent_window: String, pub types: SourceTypes, pub multiple: bool,
    pub persist_mode: u32,              // 0 hides "Remember"; 1/2 shows it
    pub cursor_default_visible: bool, pub remember_default: bool,
    pub preselect: Vec<SourceRef>,
}
pub enum PickOutcome {
    Selected { sources: Vec<SourceRef>, cursor_visible: bool, remember: bool },
    Cancelled,
    Unavailable,                        // no skarn_portal manager (--dev) or compositor refused
}

pub struct CastRequest { pub source: SourceRef, pub stream_id: String }  // stream_id = the public "id" (§7.5)
pub struct StreamInfo {
    pub cast: CastId, pub node_id: u32, pub serial: Option<u64>,
    pub source_type: u32, pub position: Option<(i32, i32)>, pub size: (i32, i32),
    pub mapping_id: String, pub stream_id: String, pub persisted: PersistedSource,
}
pub enum CastError { NoPipeWire(String), SourceGone, Timeout(&'static str), Wayland(String), Unsupported }

pub enum MediaCommand {
    Ready,
    Pick { id: OpId, req: PickRequest, reply: oneshot::Sender<PickOutcome> },
    CancelPick { id: OpId },
    ResolveRestore { sources: Vec<PersistedSource>, types: SourceTypes,
                     reply: oneshot::Sender<Vec<Option<SourceRef>>> },
    StartCasts { session: SessionKey, casts: Vec<CastRequest>, cursor: CursorMode,
                 reply: oneshot::Sender<Result<Vec<StreamInfo>, CastError>> },
    StopCasts { session: SessionKey },
    ShortcutsDialog { id: OpId, req: ShortcutsDialogRequest, reply: oneshot::Sender<ShortcutsDialogOutcome> },
    CancelShortcutsDialog { id: OpId },
    RegisterShortcut { key: ShortcutKey, trigger: String },
    UnregisterShortcut { key: ShortcutKey },
    DialogParent { id: OpId, pid: i32, parent_window: String, modal: bool },
    ReleaseDialogParent { id: OpId },
    Shutdown,
}

pub enum MediaEvent {
    CastEnded { session: SessionKey, cast: CastId, reason: EndReason },   // stopped/unplugged/pw error
    ShortcutActivated { key: ShortcutKey, time_ms: u64, activation_token: Option<String> },
    ShortcutDeactivated { key: ShortcutKey, time_ms: u64 },
    ShortcutRejected { key: ShortcutKey, reason: RejectReason },
    Fatal(String),                                                        // Wayland connection gone
}

pub struct MediaHandle { tx: calloop::channel::Sender<MediaCommand> }   // Clone + Send
```

`oneshot` is `tokio::sync::oneshot`: its `Sender::send` is synchronous, so the media thread can
reply without a runtime. Events go over `tokio::sync::mpsc::UnboundedSender<MediaEvent>`, and the
D-Bus side runs one task `event_pump` that dispatches them. A dropped reply sender (the media
thread died) maps to response 2.

### 5.3 PipeWire loop inside calloop (`pipewire/mod.rs`)

```rust
pw::init();
let loop_ = pw::loop_::LoopRc::new(None)?;
unsafe { loop_.enter() };                         // once, on the media thread; leave() at shutdown (xdpw pattern)
let fd = rustix::io::fcntl_dupfd_cloexec(loop_.fd(), 3)?;          // OwnedFd for calloop
handle.insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, state: &mut MediaState| {
    unsafe { state.pw.loop_.iterate_unguarded(pw::loop_::Timeout::None) };  // dispatch ready sources
    state.after_pw_dispatch();                    // drain deferred work queued by callbacks (§5.4)
    Ok(PostAction::Continue)
})?;
// Context/core are created lazily on the first StartCasts: ContextRc::new(&loop_, props!{application.name}),
// context.connect_rc(None); a core listener's `error` with res == -EPIPE marks the core dead (§8.8).
```

Entering once and never leaving between iterations keeps the loop "owned" by the media thread.
PipeWire calls made outside `iterate` (e.g. `trigger_process` from a Wayland handler) are then
treated as in-loop, exactly as in xdpw.

### 5.4 Re-entrancy rules (PipeWire callbacks vs. calloop state)

PipeWire listener closures are `'static` and get only their own user data, not `&mut MediaState`.
Each cast therefore has `Rc<RefCell<CastCore>>`, shared by the listener user data and
`MediaState.casts[cast_id]`. The `StreamRc` handle lives in `MediaState` **outside** the RefCell.

1. A PipeWire callback may borrow only its own `CastCore`. Inside it, it may call
   `dequeue_raw_buffer`, `queue_raw_buffer`, `update_params` and send Wayland requests. It must
   **not** call `trigger_process` and must not reach other casts. Work that needs the whole state
   (end the cast, notify D-Bus, create timers) goes onto `CastCore.deferred: Vec<Deferred>`.
   `MediaState::after_pw_dispatch()` drains it right after `iterate_unguarded` returns.
2. Wayland `Dispatch` handlers run with `&mut MediaState`. They clone the `Rc`, `borrow_mut()`,
   update, **drop the borrow**, and only then call `queue_raw_buffer` and `trigger_process` on the
   `StreamRc`.
3. Nothing calls `iterate_unguarded` while holding a `CastCore` borrow. Only the Generic source
   calls it, and it holds none.
4. Destroying a stream happens in `after_pw_dispatch` or a command handler, never inside a
   PipeWire callback. The order is: drop the listener (`StreamListener::unregister`), then
   `disconnect()`, then drop the `StreamRc`, then drop the Wayland objects.

---

## 6. D-Bus layer

### 6.1 Objects and paths

| Path | Interface(s) | Lifetime |
|------|--------------|----------|
| `/org/freedesktop/portal/desktop` | `org.freedesktop.impl.portal.ScreenCast`, `…GlobalShortcuts`, `…FileChooser` | process |
| `handle` (e.g. `/org/freedesktop/portal/desktop/request/1_42/t`) | `org.freedesktop.impl.portal.Request` | duration of one method call |
| `session_handle` (e.g. `/org/freedesktop/portal/desktop/session/1_42/s`) | `org.freedesktop.impl.portal.Session` (+ property `version`=1) | CreateSession → close |

### 6.2 Request objects (`dbus/request.rs`)

```rust
pub struct RequestObject { cancel: CancellationToken }
#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestObject {
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()> {
        core().check_sender(&hdr)?;
        self.cancel.cancel();                // the owning method removes the object when it returns
        Ok(())
    }
}
pub struct RequestGuard { conn: Connection, path: OwnedObjectPath, pub cancel: CancellationToken }
impl RequestGuard {
    pub async fn export(conn: &Connection, path: &ObjectPath<'_>) -> zbus::Result<RequestGuard>;
    pub async fn finish(self);               // object_server().remove::<RequestObject,_>(path)
}
impl Drop for RequestGuard { /* if finish() wasn't awaited: tokio::spawn(remove) */ }
```

**Rule:** every impl method with a `handle` argument calls `RequestGuard::export` as its very first
`await`, including the quick ones (F5). zbus spawns one task per call. On a current-thread runtime
tasks start in FIFO order, and `ObjectServer::at` does not contend, so the guard exists before the
task for a following `Close` runs. The remaining race (a Close delivered before the export) is
harmless: the frontend drops our late reply because its request is no longer exported.

UI-bearing methods `tokio::select!` on `guard.cancel.cancelled()`, the session's cancel token
(§6.3) and the work future. On cancel they undo their side effects (cancel the picker, kill the
child, stop casts) and return `(1, {})`.

### 6.3 Session objects (`dbus/session.rs`)

```rust
pub struct SessionObject { key: SessionKey }
#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionObject {
    async fn close(&self, #[zbus(header)] hdr: Header<'_>) -> zbus::fdo::Result<()>;  // reply now, tear down async
    #[zbus(signal)] async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    #[zbus(property(emits_changed_signal = "const"), name = "version")] fn version(&self) -> u32 { 1 }
}
pub enum SessionKind { ScreenCast(ScreenCastSession), Shortcuts(ShortcutsSession) }
pub struct SessionEntry { pub app_id: String, pub kind: SessionKind, pub cancel: CancellationToken }
pub struct SessionTable(std::sync::Mutex<HashMap<SessionKey, SessionEntry>>);  // never held across .await
```

There are two close paths, and both run the same `close_session(key, emit_closed)`:

* **Frontend → us:** `Session.Close()` replies at once, spawns
  `close_session(key, emit_closed = false)`, cancels the session token and removes the object.
  ScreenCast sends `StopCasts`; GlobalShortcuts unregisters its grabs.
* **Us → frontend:** a source is lost, PipeWire fails, or we shut down. We emit `Closed` through
  `SignalEmitter::new(&conn, key)` and then remove the object.

Each close updates the runtime session file (§13.3).

### 6.4 Sender authorisation (`dbus/sender.rs`)

A task watches `NameOwnerChanged` for `org.freedesktop.portal.Desktop`. It starts from
`get_name_owner` and keeps the owner in a `tokio::sync::watch::Receiver<Option<OwnedUniqueName>>`.
Every method on the three portal interfaces and on Request/Session objects calls
`check_sender(&hdr)`. If `hdr.sender()` is not the current owner, the call fails with
`fdo::Error::AccessDenied`. `--allow-any-sender` disables the check for the private-bus tests.
Property reads (the frontend's `GetAll`) are not checked.

### 6.5 Option parsing and responses (`dbus/options.rs`)

* Methods take `options: HashMap<String, OwnedValue>` and read keys leniently:
  `opt::<T>(&options, "key") -> Option<T>`, where a key with the wrong type is logged at `warn`
  and ignored.
  * Structured values use `zvariant::Structure::try_into()`, the pattern from xdpc
    `screencast.rs`.
  * Unknown keys are ignored.
  * Strings are capped at 4 KiB and arrays at 256 entries; larger values are ignored and logged.
* Responses are `(u32, HashMap<String, OwnedValue>)` with `#[zbus(out_args("response", "results"))]`.
  Constants: `SUCCESS = 0`, `CANCELLED = 1`, `OTHER = 2`.
* A Rust error inside a method becomes `OTHER` with a logged reason. D-Bus errors are reserved for
  malformed calls and access denials.

### 6.6 Properties and versions

| Interface | Property | Value |
|-----------|----------|-------|
| ScreenCast | `AvailableSourceTypes` (u, const) | `caps.source_types` (3 normally) |
| ScreenCast | `AvailableCursorModes` (u, const) | 3, or 7 after WP-P10 |
| ScreenCast | `version` (u, const) | 6 |
| GlobalShortcuts | `version` (u, const) | 2 |
| FileChooser | — | the impl interface has no properties |
| Session | `version` (u, const) | 1 |

All are fixed before the name is requested (§3.2 step 4), because the frontend copies them once
(F3).

---

## 7. ScreenCast

### 7.1 Session state machine (`screencast/session.rs`)

```
            CreateSession            SelectSources               Start (ok)
  (none) ────────────────▶ Created ───────────────▶ Selected ───────────────▶ Started{casts}
                              │                        │  Start: ▶ Starting ──┘   │
                              │                        │           │ fail/cancel  │ all casts ended
                              └────────── Close / app gone / fatal ▼──────────────▼
                                                              Closed (object removed)
```

* `ScreenCastSession { state, select: Option<SelectOpts>, casts: Vec<CastId> }`.
* `SelectOpts { types: SourceTypes, multiple: bool, cursor_mode: CursorMode, persist_mode: u32, restore: Option<RestoreV1> }`.
* A method called in the wrong state returns `(2, {})` and logs; the frontend already guards these
  cases.

### 7.2 CreateSession(handle, session_handle, app_id, options)

Export the RequestGuard. Insert a `SessionEntry` with an empty `ScreenCast` kind and serve the
`SessionObject` at `session_handle`. Return `(0, {"session_id": s(last path element)})`.

### 7.3 SelectSources(handle, session_handle, app_id, options)

Parse the options into `SelectOpts`:

| Key | Handling |
|-----|----------|
| `types` | Default MONITOR. Mask with `caps.source_types`; if the result is 0, use MONITOR, or 2 if only WINDOW is available. |
| `multiple` | Default false. |
| `cursor_mode` | Default Hidden; must be one advertised bit, otherwise Hidden. |
| `persist_mode` | Default 0, clamped to ≤2. |
| `restore_data` | Decoded by `restore::decode` (§7.9.2). Invalid data → `None`, with a debug log that never includes the payload. |

Store the options, move to `Selected` and return `(0, {})`. No UI and no media work happens here.

### 7.4 Start(handle, session_handle, app_id, parent_window, options)

```
guard = RequestGuard::export(handle)
state Selected -> Starting
sel = None
if let Some(r) = select.restore:                                       // §7.9.3
    if r.app_id == app_id and every kind in r.sources is allowed by select.types:
        resolved = media.ResolveRestore(r.sources, select.types).await
        if resolved.all(Some) and (select.multiple or resolved.len()==1):
            sel = Selection { sources: resolved, cursor_visible: r.cursor_visible, remember: persist_mode>0,
                              stream_ids: r.stream_ids }
        else preselect = resolved.flatten()
if sel.is_none():
    if !caps.picker: return (2, {})                                    // --dev without skarn_portal
    outcome = select! { media.Pick(PickRequest{ app_id, parent_window, types, multiple, persist_mode,
                          cursor_default_visible: cursor_mode != Hidden, remember_default: true,
                          preselect }) , guard.cancel, session.cancel => CancelPick + return (1,{}) }
    Cancelled -> close session (emit Closed? no: the frontend closes it on response != 0) ; return (1, {})
    Unavailable -> return (2, {})
    Selected{..} -> sel (fresh stream ids "0","1",… by position)
cursor = effective_cursor(select.cursor_mode, sel.cursor_visible)     // §7.6
streams = select! { media.StartCasts(session, casts(sel), cursor), cancel => StopCasts + (1,{}) }
   Err(e) -> log e; return (2, {})
state -> Started{casts}
persist = if sel came from the picker && !sel.remember { 0 } else { select.persist_mode }
results = { "streams": a(ua{sv}) from StreamInfo (§7.5) }
if persist > 0: results += { "persist_mode": u(persist), "restore_data": encode(RestoreV1 from streams) }
guard.finish(); return (0, results)
```

On a non-zero response the frontend closes the session itself (`start_done`, `screen-cast.c:856-898`).
It then calls our `Session.Close`, which runs `StopCasts`. We therefore do not emit `Closed` on
Start failure.

### 7.5 Stream properties (`streams` entries `(node_id, a{sv})`)

| Key | Output stream | Workspace stream | Window stream |
|-----|---------------|------------------|---------------|
| `source_type` (u) | 1 | 1 | 2 |
| `position` (ii) | xdg-output logical x,y | min x,y of all outputs | omitted ("only for monitor streams") |
| `size` (ii) | xdg-output logical w,h | logical bounding box w,h | logical size from the picker/identity if Skarn provides it, else capture `buffer_size` |
| `mapping_id` (s) | connector (`"DP-1"`) | `"skarn-workspace"` | `"window:<identifier>"` |
| `id` (s) | stream id from the pick (`"0"`, `"1"`, …) or from restore data (stable across restores) | same | same |
| `pipewire-serial` (t) | `object.serial` of our node | same | same |

The node id is `stream.node_id()` once the stream reaches `Paused`. The serial is parsed from
`stream.properties().get("object.serial")` (verified in the probe).

### 7.6 Cursor modes and the picker toggle

`effective_cursor(requested, visible)`:

| Toggle | App requested | Result |
|--------|---------------|--------|
| off | anything | Hidden (`paint_cursors = 0`, no cursor meta) |
| on | Metadata, supported | Metadata (`paint_cursors = 0` + cursor session, §8.10) |
| on | anything else | Embedded (`paint_cursors = 1`) |

The toggle defaults to on unless the app asked for Hidden. The cursor mode is fixed for the
lifetime of the capture session; changing it means a new ext-image-copy-capture session, which is
never needed because the choice is made before the casts start.

### 7.7 The workspace source

* The picker offers "Entire workspace" only when MONITOR is allowed.
* `SourceRef::Workspace` is turned into a source by
  `skarn_portal_manager_v1.create_workspace_source(new ext_image_capture_source_v1)` and then used
  like any other source.
* Skarn chooses its pixel size, e.g. the bounding box at the highest output scale, and resends
  constraints when the layout changes (§8.7).
* It is reported as a MONITOR stream (D3). VIRTUAL means "extend with a new virtual monitor", which
  apps such as streaming hosts would try to use and we cannot provide.

### 7.8 How a started session ends

| Cause | Effect |
|-------|--------|
| App or frontend `Session.Close` | `StopCasts` |
| Capture session `stopped` (output unplugged, window closed, Skarn revoked sharing) | That cast ends |
| PipeWire stream `Error` or `Unconnected` after streaming | That cast ends |
| PipeWire core dead | Every cast ends |
| Wayland gone | Every session closes |

When a session's last cast ends, the D-Bus side closes the session with `emit_closed = true`, and
the frontend forwards `Closed` to the app. A session with several streams stays open while at least
one stream lives; the consumer of a dead stream sees its node disappear.

### 7.9 Restore data (session token)

#### 7.9.1 Format — `("skarn", 1, v)` where `v` is an `a{sv}`:

```
"app_id"          s     app id the data was issued for ("" for host apps without one)
"cursor_visible"  b     the picker toggle
"sources"         aa{sv}, 1..=16 entries, each:
     "kind"       s     "output" | "window" | "workspace"
     "id"         s     public stream id, reused on restore
     output:  "connector" s, "make" s, "model" s, "serial" s       (from skarn_portal output identity)
     window:  "app_id" s, "title" s, "identifier" s                (ext-foreign-toplevel-list)
"issued"          t     unix seconds (diagnostics only)
```

Why `a{sv}`: unknown keys are ignored and new keys need no version bump. The version (the `u`
element) is bumped only for incompatible meaning. The `(suv)` shape is built as
`Value::from((String, u32, Value::from(dict)))`, and a unit test asserts the signature `"(suv)"`
because the frontend checks it (`RESTORE_DATA_TYPE`, `xdp-session-persistence.c:31`).

#### 7.9.2 Decoding

Decoding is strict and bounded:

* vendor must be `"skarn"` and version `1`;
* at most 16 sources, each string at most 512 bytes;
* `kind` must be known, and each kind must have its required fields.

Anything else yields `None`, which means "prompt normally", as the spec requires for foreign or
invalid data.

#### 7.9.3 Matching (media thread, `media/restore_match.rs`)

These are pure functions over `&Model`. Every entry must resolve, and no two entries may resolve
to the same live source.

* **Output:**
  1. If the persisted serial is non-empty: the unique output with equal
     `(make, model, serial)`.
  2. Otherwise the output with equal `(connector, make, model)`.
  3. Otherwise, if the persisted serial is empty: the unique output with equal `(make, model)`.
     This covers a monitor moved to another port.
  4. Otherwise no match.

  If both sides have serials and they differ, it is a different physical unit, so rule 3 does not
  apply. Two identical monitors without serials fall back to the connector.
* **Window:**
  1. The live toplevel with equal `identifier`. Identifiers are stable while Skarn runs, which
     covers transient mode and app restarts within the session.
  2. Otherwise the unique toplevel with equal `app_id` and an **exactly** equal title.
  3. Otherwise the unique toplevel with equal `app_id`.
  4. Otherwise no match. The app id must be non-empty for rules 2 and 3.
* **Workspace:** matches whenever at least one output exists.
* If any entry fails, open the picker with the resolved subset preselected.

#### 7.9.4 Persistence semantics

* **"Remember" is shown only when `persist_mode > 0`.** Its label is "Remember while the app runs"
  for 1 and "Remember this selection" for 2. It defaults to on, because the app explicitly asked
  for persistence.
* Unchecking it returns `persist_mode = 0`, and the frontend saves nothing (F8).
* A restore that succeeds without the picker returns the requested `persist_mode` and **fresh**
  `restore_data`, rebuilt from live identities (the title may have changed). The frontend deleted
  the old entry on use (F7), so the data must be sent again.
* Data issued for another app id is ignored.
* Revocation happens in the frontend's permission store, table `screencast`:
  `busctl --user call org.freedesktop.impl.portal.PermissionStore /org/freedesktop/impl/portal/PermissionStore org.freedesktop.impl.portal.PermissionStore Delete ss screencast <token>`.
  WP-P13 adds `xdg-desktop-portal-skarn permissions list|revoke APP_ID`, a thin wrapper around
  `Lookup`/`Delete` on that table.

---

## 8. Capture pipeline (media thread)

### 8.1 Wayland globals bound

| Global | Version | Required? |
|--------|---------|-----------|
| `wl_output` (each) | 4 (`name`) | yes |
| `zxdg_output_manager_v1` | 3 | yes (logical geometry) |
| `wl_shm` | 1 | yes |
| `zwp_linux_dmabuf_v1` | 4 (`get_default_feedback` → `main_device` fallback) | optional: shm-only without it |
| `ext_output_image_capture_source_manager_v1` | 1 | MONITOR support |
| `ext_foreign_toplevel_image_capture_source_manager_v1` | 1 | WINDOW support |
| `ext_image_copy_capture_manager_v1` | 1 | ScreenCast at all |
| `ext_foreign_toplevel_list_v1` | 1 | WINDOW support and window restore |
| `wl_seat` | ≤ 7, for `get_pointer` | Metadata mode only |
| `skarn_portal_manager_v1` | 1 | picker, workspace, identity, shortcuts, dialog parent |

Outputs and toplevels are tracked dynamically (registry `global`/`global_remove`, toplevel
`closed`) in `Model`:

* `OutputInfo { global, wl_output, xdg_output, connector, description, make, model, serial, logical: Rect, refresh_mhz, transform, scale }`.
* `ToplevelInfo { handle, identifier, app_id, title }`.

### 8.2 Per-cast state machine (`capture/mod.rs`)

```rust
struct Cast {                               // in MediaState.casts
    id: CastId, session: SessionKey, source_ref: SourceRef,
    source: ExtImageCaptureSourceV1, capture: ExtImageCopyCaptureSessionV1,
    stream: Option<StreamRc>, listener: Option<StreamListener<Rc<RefCell<CastCore>>>>,
    core: Rc<RefCell<CastCore>>, timer: Option<RegistrationToken>, cursor: Option<CursorCapture>,
    pending_start: Option<StartWaiter>,     // resolves the StartCasts reply
}
struct CastCore {
    constraints: Constraints,               // committed on `done`
    pending: ConstraintsBuilder,            // accumulating until `done`
    negotiated: Option<Negotiated>,         // format, modifier or shm, size, max_framerate
    slots: HashMap<*mut pw_buffer, BufferSlot>,   // keyed by pw_buffer; user_data also points here
    in_flight: Option<InFlight>,            // frame proxy + pw_buffer + request time
    spare: Option<*mut pw_buffer>,          // dequeued but unused (failed / pending import)
    stream_state: StreamState, seq: u64, next_allowed: Instant,
    dmabuf_broken: bool, fail_count: u32, deferred: Vec<Deferred>,
}
```

| State | Entered when | Leaves on |
|-------|--------------|-----------|
| `AwaitConstraints` | `create_session` sent | first `done` → create + connect the PipeWire stream → `Negotiating` (3 s timeout → `CastError::Timeout("constraints")`) |
| `Negotiating` | stream connected, or renegotiation started | Format fixed, Buffers set, ≥1 slot with a `wl_buffer`, and state `Streaming` → `Idle` |
| `Idle` | buffers usable | `try_capture()` succeeds → `InFlight`; pacing timer; `process` callback |
| `InFlight` | `capture` sent | `ready` → queue → `Idle`; `failed(...)` (§8.8) |
| `Renegotiating` | `done` with a changed size or format set | throttle expires → `update_params` → `Negotiating` |
| `Ended` | `stopped`, `failed(stopped)`, stream error, StopCasts | teardown (§5.4 rule 4), `CastEnded` |

`StartCasts` replies once every cast reaches `Paused` with a node id (3 s timeout, `Timeout("node")`).
If one cast fails, all casts created for that request are torn down and the reply is an error.

`try_capture()`:

1. Return if `stream_state != Streaming`, there is a frame in flight, or `Renegotiating`.
2. If `now < next_allowed`, arm the calloop `Timer` for `next_allowed` and return.
3. Take `spare`, or call `dequeue_raw_buffer()`. If null, return; the `process` callback, or a
   retry timer at the frame interval (xdpw `pwr_arm_process_retry`), brings us back.
4. If the slot's `wl_buffer` is not ready (dmabuf import pending), keep it as `spare` and return.
5. `capture.create_frame()` with user data `(cast_id, generation)`. `attach_buffer(slot.wl_buffer)`.
   `damage_buffer(r)` for each rect of `slot.damage`, which is the full buffer for a new slot,
   otherwise the union of every frame's damage since this slot was last written. Then `capture()`.
6. Record `InFlight { frame, pw_buffer, requested_at: now }`.

On `ready`:

* **Header meta:** `pts` = the presentation time in ns (CLOCK_MONOTONIC), or `clock_gettime`
  now if none came; `seq = seq++`; `flags = 0`.
* **VideoDamage meta:** the frame's damage events, at most 16 rects. Overflow rects are merged
  into the last one, and the list is terminated with a zero-size region (xdpw `:262-300`).
* **VideoTransform meta:** set from the frame's `transform` event (normally `NORMAL`).
* **Chunks:** `chunk.flags = 0`, with offset, stride and size as set in `add_buffer`.
* **Damage bookkeeping:** clear this slot's damage and add the frame damage to every other slot.
* **Queue:** drop the borrow, then `queue_raw_buffer(buf)` and `trigger_process()`.
* **Pacing:** `next_allowed = requested_at + 1/max_fps`, where `max_fps` comes from the
  negotiated `maxFramerate`, or else the announced default.
* Then `try_capture()`. ext-image-copy-capture holds the capture until the source is damaged
  (except the first frame), so an idle desktop produces no frames and no work.

### 8.3 Formats (`pipewire/formats.rs`)

| DRM fourcc (wl_shm code) | SPA format | Use |
|--------------------------|------------|-----|
| XRGB8888 (`1`) | `BGRx` | monitor preferred |
| XBGR8888 | `RGBx` | monitor |
| ARGB8888 (`0`) | `BGRA` | window preferred (translucency, rounded corners) |
| ABGR8888 | `RGBA` | window |
| XRGB2101010 / XBGR2101010 / ARGB2101010 / ABGR2101010 | `xRGB_210LE` / `xBGR_210LE` / `ARGB_210LE` / `ABGR_210LE` | only if the compositor offers them **and** the probe allocates them (never on NVIDIA today); always after the 8-bit formats |

Order of EnumFormat params:

1. dmabuf formats (preferred order ∩ the compositor's `dmabuf_format` set ∩ probe-allocatable);
2. shm formats (∩ `shm_format`).

`wl_shm` formats 0 and 1 are the ARGB/XRGB8888 enum values; all other formats use the fourcc code.
HDR outputs are Skarn's job: capture into these formats must be SDR sRGB (§11.2).

### 8.4 PipeWire negotiation (`pipewire/params.rs`, `pipewire/stream.rs`)

**Stream creation** uses `StreamRc::new(core, "xdg-desktop-portal-skarn", properties!{…})` with:

* `media.class = "Video/Source"`, `media.role = "Screen"`;
* `node.name = "xdg-desktop-portal-skarn"`;
* `node.description = <label>`: `"DP-1 — Dell U2720Q"`, `"Window — Firefox"` or
  `"Entire workspace"`.

It is connected with `connect(Direction::Output, None, DRIVER | ALLOC_BUFFERS, &mut params)`.

**EnumFormat per dmabuf format** is built with `pod::Object { type_: SPA_TYPE_OBJECT_Format, id: SPA_PARAM_EnumFormat, properties }`:

* `mediaType = Id(video)`, `mediaSubtype = Id(raw)`, `VIDEO_format = Id(spa_fmt)`;
* `VIDEO_modifier`: flags `MANDATORY | DONT_FIXATE`, value
  `Choice(Long, Enum { default: m0, alternatives: [m0, m1, …] })`. The list is the compositor's
  modifiers for this fourcc filtered by the probe cache; `DRM_FORMAT_MOD_INVALID` is never
  included.
* `VIDEO_size = Rectangle(buffer_size)`;
* `VIDEO_framerate = Fraction(0/1)`, i.e. variable;
* `VIDEO_maxFramerate = Choice(Fraction, Range { default: F/1, min: 1/1, max: F/1 })`, where `F` is
  the refresh (`refresh_mhz/1000`, rounded) of the output, or the maximum over outputs for
  window/workspace, capped by `SKARN_PORTAL_MAX_FPS`, else 240.

**EnumFormat per shm format:** the same object without the modifier property.

**`param_changed(SPA_PARAM_Format, Some(pod))`:**

1. `VideoInfoRaw::parse(pod)` gives the format, size and max framerate.
2. Look up the modifier property with `pod.as_object()?.find_prop(Id(SPA_FORMAT_VIDEO_modifier))`.
3. **If it is present and its flags contain `DONT_FIXATE`:**
   1. Deserialize the choice (`PodDeserializer::deserialize_from::<Value>`, as in xdpc
      `:357-368`) and take the candidates `(default ∪ alternatives) ∩ compositor list`.
   2. `alloc::test_alloc(fourcc, &candidates)` (§8.5) returns modifier `M`.
   3. On success: `update_params([fixated(format, M), …all original EnumFormats])`, where
      `fixated` has modifier flags `MANDATORY` only and value `Long(M)`.
   4. On failure: set `dmabuf_broken = true` and `update_params(shm-only EnumFormats)`.
   5. Return. The Buffers param is not set yet.
4. **If it is present and fixed:** set `Buffers { buffers: Range(3, 2, 8), blocks: plane_count(fourcc, M) or 1, align: 16, dataType: Choice(Int, Flags { default: 1<<SPA_DATA_DmaBuf, flags: [1<<SPA_DATA_DmaBuf] }) }`.
5. **If it is absent (shm):** set `Buffers { buffers: Range(3,2,8), blocks: 1, size: stride*h, stride: w*4, align: 16, dataType: Flags(1<<SPA_DATA_MemFd) }`.
6. Also set Meta params:
   * `Header` (size of `spa_meta_header`);
   * `VideoDamage` (size `Range(16×sizeof spa_meta_region, 1×, 16×)`);
   * `VideoTransform` (size of `spa_meta_videotransform`);
   * `Cursor` in Metadata mode only (§8.10).
7. Call `update_params([Buffers, Meta…])`.

`param_changed(Format, None)`, i.e. the format was cleared, means buffers will be removed. Drop
`negotiated` and stay in `Negotiating`.

**`add_buffer(pw_buffer)`** reads `datas[0].type_`:

* **DmaBuf bit set:** allocate a bo (§8.5). For each plane `i`, record `fd_for_plane(i)`, and set
  `spa_data[i]`:
  * `type_ = SPA_DATA_DmaBuf`, `flags = SPA_DATA_FLAG_READABLE`;
  * `fd` = raw fd (we keep the `OwnedFd` in the slot), `mapoffset = 0`,
    `maxsize = stride*h`;
  * `chunk { offset = bo.offset(i), stride = bo.stride_for_plane(i), size = stride*h }`. Never 0:
    some consumers treat size 0 as "no data" (xdpw `:593-598`).

  Then create the `wl_buffer` **asynchronously**:
  `dmabuf.create_params()` → `add(fd, i, offset, stride, mod_hi, mod_lo)` for each plane →
  `create(w, h, fourcc, 0)`. `created(wl_buffer)` is handled through
  `event_created_child!(MediaState, ZwpLinuxBufferParamsV1, [0 => (WlBuffer, SlotRef)])`.
  `failed` sets `dmabuf_broken = true` and queues `Deferred::FallbackToShm`, which calls
  `update_params(shm formats)` (PipeWire then removes and re-adds the buffers).
  **Never `create_immed`:** Skarn answers a failed immediate import with a protocol error that
  kills the client (`src/state.rs:1145-1148`).
* **MemFd bit set:** `memfd_create("skarn-portal", CLOEXEC | ALLOW_SEALING)`, then
  `ftruncate(stride*h)`. The pool is `wl_shm.create_pool(fd, size)`, the buffer
  `pool.create_buffer(0, w, h, stride, shm_fmt)`, and the pool is destroyed right after. Set
  `spa_data[0]`:
  * `type_ = MemFd`, `flags = READABLE | MAPPABLE`;
  * `fd` = raw memfd, `mapoffset = 0`, `maxsize = size`;
  * `chunk { 0, stride, size }`.
* **Otherwise:** log, and move the cast to `Ended`.

Finally set `(*pw_buffer).user_data` to the slot key and mark the slot with full damage.

**`remove_buffer(pw_buffer)`:** drop the slot, which destroys the `wl_buffer`, then the bo, then
the fds. Set `spa_data[i].fd = -1` and clear `in_flight`/`spare` if they point at this buffer. If a
frame is in flight on it, destroy the frame proxy; its late events are ignored because the
generation mismatches.

**`state_changed`:**

* `Paused` (first time): resolve the start waiter with `node_id` and serial. When coming from
  `Streaming`, stop capturing (let an in-flight frame finish, then keep its buffer as `spare`).
* `Streaming`: `try_capture()` through deferred work.
* `Error(msg)` or `Unconnected`: `Ended`.

**`process`:** only schedules `Deferred::TryCapture` (a buffer may have come back).

### 8.5 Buffer allocation (`capture/dmabuf.rs`, `capture/shm.rs`)

* **Device:** `dmabuf_device` gives a `dev_t`. `GbmDevices::get(dev_t)` resolves a render node:
  * if the minor is ≥ 128, open `/dev/dri/renderD<minor>` directly;
  * otherwise read `/sys/dev/char/<maj>:<min>/device/drm/`, pick the `renderD*` entry and open
    `/dev/dri/<entry>` with `O_RDWR|O_CLOEXEC`.
  * If no `dmabuf_device` was sent, use the linux-dmabuf default feedback `main_device`. If there
    is none either, the cast is shm only.
  * Devices are cached by dev_t for the process lifetime.
* **Allocation ladder**, `alloc(fourcc, w, h, candidates)`:
  1. If `candidates == [LINEAR]`: `create_buffer_object_with_modifiers2(w, h, fmt, [LINEAR], empty())`.
  2. Otherwise `…(candidates without LINEAR, RENDERING)`, then `…(candidates, RENDERING)`, then
     `…(candidates, empty())`, then, if LINEAR is a candidate, `…([LINEAR], empty())`.
  3. If the bo reports `Modifier::Invalid` and LINEAR was the only candidate, record LINEAR (the
     ARCHITECTURE.md trap).
  4. The implicit-modifier API (`create_buffer_object`) is never used: on NVIDIA it produced a
     modifier outside every list (§1.4).
* **Probe cache:** `(dev_t, fourcc, modifier) → bool`, filled on the first `done` of each cast by
  allocating 64×64 with the same ladder per modifier. Only probed-true modifiers are announced. On
  the target this drops all 10-bit formats and keeps LINEAR + block-linear for the 8-bit ones.
* **Test allocation** at fixation time uses the real size, and the bo is kept as the first slot's
  bo when sizes match (a cheap optimisation, not required).
* **shm stride** is `w * 4` for every supported format (4 bytes per pixel).

### 8.6 Frame timing summary

* The capture rate is paced by the negotiated `maxFramerate` (§8.2). An output's refresh bounds
  the default.
* Timestamps come from the frame's `presentation_time` (CLOCK_MONOTONIC), which is PipeWire's
  convention for video `pts`.
* The stream is the driver: every queued frame is followed by `trigger_process()`, and nothing
  runs a graph cycle otherwise.

### 8.7 Renegotiation (size or format change)

The compositor resends constraints and then `done`, e.g. after an output mode or scale change, a
window resize, or a workspace layout change. A frame in flight fails with `buffer_constraints`.

* **Handling:** if the new `buffer_size` or format set differs from the negotiated one, the cast
  enters `Renegotiating`. The in-flight buffer, if any, is kept as `spare`. When the throttle
  expires, rebuild the EnumFormat list for the new constraints and call `update_params`. PipeWire
  and the consumer renegotiate (`param_changed`, possibly the DONT_FIXATE round again), buffers are
  removed and re-added, and the stream returns to `Idle`.
* **Throttle** (for interactive window resizes): renegotiate immediately if the last renegotiation
  was more than 250 ms ago. Otherwise renegotiate at `last + 250 ms` with the newest constraints.
  During a drag the stream updates about 4 times a second instead of freezing, and PipeWire is not
  flooded.
* **Start results report the initial size.** Later sizes reach consumers through the format
  (consumers such as OBS follow format changes).

### 8.8 Failure handling

| Event | Action |
|-------|--------|
| `frame.failed(buffer_constraints)` | keep the buffer as `spare`; wait for the new `done` (§8.7). If none arrives within 1 s, re-run `try_capture` once, then end the cast. |
| `frame.failed(unknown)` | `fail_count += 1`; retry after 100 ms; after 5 consecutive failures end the cast (`EndReason::CaptureFailed`) |
| `frame.failed(stopped)` / `session.stopped` | end the cast (`EndReason::SourceGone`) |
| linux-dmabuf `failed` | `dmabuf_broken` → shm renegotiation (§8.4) |
| GBM alloc failure in `add_buffer` | `dmabuf_broken` → shm renegotiation, and leave `spa_data` untouched. PipeWire gets a buffer with fd −1; the consumer drops it because the renegotiation follows immediately. |
| stream `Error` | end the cast; log the PipeWire message |
| core `error(id = PW_ID_CORE, res = -EPIPE)` | the PipeWire daemon went away: end every cast (`EndReason::PipeWireGone`) and drop the context/core. The next `StartCasts` reconnects. xdpw exits the process here (`pipewire_screencast.c:744-752`); we recover instead. |
| PipeWire not running at `StartCasts` | `CastError::NoPipeWire` → response 2 |
| a Wayland protocol error | the connection is dead → `MediaEvent::Fatal` → shutdown (§3.6) |

### 8.9 Multiple streams and sessions

* Each cast is independent: its own capture session, PipeWire node, buffer pool and pacing.
* Casts of the same output in two sessions are two capture sessions; Skarn copies twice, which is
  cheap on the GPU.
* The GBM device and probe caches are shared.
* A PipeWire node can serve several consumers, and PipeWire shares the buffers.

### 8.10 Metadata cursor mode (WP-P10)

The portal side only; it needs Skarn's cursor sessions (§11.2).

* **Setup:**
  1. `create_pointer_cursor_session(source, wl_pointer)`, where the pointer comes from
     `wl_seat.get_pointer`. The portal has no surfaces, so it receives no pointer events.
  2. `cursor_session.get_capture_session()` gives a normal copy-capture session. Its
     `buffer_size` is the cursor image size and it uses shm ARGB8888.
  3. That session is captured into one memfd slot. It "may wait … for the source content to
     change", so each `ready` means a new cursor image.
  4. `enter`, `leave`, `position` and `hotspot` update `CursorState { inside, x, y, hotspot, image_serial }`.
* **Meta:** `SPA_META_Cursor` with size
  `sizeof(spa_meta_cursor) + sizeof(spa_meta_bitmap) + 256*256*4`; larger images are downscaled.
  It is filled on every queued buffer:
  * `id = 1` while inside and `0` otherwise;
  * `position` and `hotspot`;
  * `bitmap_offset` is non-zero only on the first buffer after the image changed, with
    `spa_meta_bitmap { format: BGRA, size, stride, offset }`.
  * The layout struct follows xdpc `:73-140`.
* **Cursor-only updates:** when the cursor moves and no frame is in flight, dequeue a buffer, set
  `chunk.size = 0` on every data, write the cursor meta, queue it and trigger. This is paced by the
  same `next_allowed`. Mutter sends cursor-only buffers this way, and OBS and libwebrtc skip the
  image when `chunk.size == 0`. **WP-P10 verifies this against OBS and Chromium before it is
  enabled.**
* **Advertising:** `AvailableCursorModes` becomes 7 only when WP-P10 is done and the compositor
  supports cursor sessions. That is decided at startup through a capability event from
  `skarn_portal_v1` (§11.1) and can be disabled with `SKARN_PORTAL_NO_METADATA=1`.

---

## 9. GlobalShortcuts (impl `version = 2`)

### 9.1 Behaviour per method

| Method | Behaviour |
|--------|-----------|
| `CreateSession(handle, session_handle, app_id, options)` | Export the Request object and the `SessionObject`. The `Shortcuts` session gets `bound: None`. Reload the store if its mtime changed. Return `(0, {})`. |
| `BindShortcuts(handle, session_handle, shortcuts a(sa{sv}), parent_window, options)` | §9.2 |
| `ListShortcuts(handle, session_handle)` | Return `(0, {"shortcuts": …})`: the session's bound list if BindShortcuts ran, otherwise the store's assigned entries for the app (F10 semantics). |
| `ConfigureShortcuts(session_handle, parent_window, options)` | No response vardict. Open the dialog in configure mode for all of the session's shortcuts and **return once the dialog has been requested**; the app should not block on the user. When the dialog finishes: update the store, re-register changed triggers, and emit `ShortcutsChanged(session, list)` to every open session of the app that bound an affected id. |
| signals | `Activated(o session, s id, t ts_ms, a{sv} {activation_token?})`, `Deactivated(...)`, `ShortcutsChanged(o, a(sa{sv}))`, emitted on `/org/freedesktop/portal/desktop` from `org.freedesktop.impl.portal.GlobalShortcuts` |

Each returned shortcut is `(id, {"description": s, "trigger_description": s})`.
`trigger_description` is the Skarn chord (`"Super+Shift+M"`), or `""` when unassigned.

### 9.2 BindShortcuts

1. Parse each entry: `id` must be non-empty and ≤ 256 bytes, `description` defaults to the id,
   and `preferred_trigger` is optional. The input is capped at 64 shortcuts.
2. `known` = store entries of `app_id`; `new` = requested ids ∉ `known`.
3. **If `new` is non-empty:**
   1. `MediaCommand::ShortcutsDialog` in `Bind` mode lists every requested shortcut. New ones are
      editable and pre-filled with `convert(preferred_trigger)` (§9.3). Known ones show their
      current trigger.
   2. The call selects on the Request cancel token. `Cancelled` gives `(1, {})` and binds nothing.
   3. `Done(assignments)` stores each new id with its trigger, which may be empty. An empty trigger
      means "declined, do not ask again"; the user can change it through `ConfigureShortcuts`.
   4. If `!caps.shortcuts` (the `--dev` path), bind nothing and return `(2, {})`.
4. For every requested id with a non-empty trigger, add this session to the registration
   `ShortcutRegistry[(app_id, id)]`. If it is the first session, send
   `MediaCommand::RegisterShortcut{key, trigger}`.
5. Set `session.bound` to the requested list and return `(0, {"shortcuts": list})`, including
   unassigned entries with `trigger_description ""`, as KDE and xdph do.

**Fan-out:**

* `ShortcutActivated{key}` becomes `Activated` for every open session in the registration.
* `ShortcutRejected{key, reason}`, for an invalid or conflicting trigger (e.g. after a Skarn config
  reload adds the same chord to `[binds]`), marks the entry inactive, keeps it in the store, and
  emits `ShortcutsChanged` with `trigger_description ""` to those sessions.
* When a session closes, it is removed from its registrations; the last one sends
  `UnregisterShortcut`.

### 9.3 Trigger conversion (`shortcuts/trigger.rs`)

The XDG shortcuts spec writes `preferred_trigger` as `MOD+MOD+keysym`, with modifiers
`SHIFT CTRL ALT NUM LOGO`. Skarn chords use `Super Shift Ctrl Alt` + an xkb keysym name
(README "Key bindings"; parser in `src/config/mod.rs`).

* Split on `+`. The last token is the keysym name, passed through unchanged; Skarn validates it.
  The others map case-insensitively: `LOGO`/`SUPER`/`MOD4` → `Super`, `CTRL`/`CONTROL` → `Ctrl`,
  `ALT`/`MOD1`/`META` → `Alt` (Skarn's own aliases), `SHIFT` → `Shift`. `NUM` (NumLock) makes the
  suggestion unusable, which gives `None`.
* Canonical order: `Super+Ctrl+Alt+Shift+Key`.
* **Policy in the portal (defence in depth):** a trigger with no modifier is dropped unless the key
  is `F1`–`F24` or an `XF86*` keysym. Bare letters must not become system-wide grabs that act as a
  keylogger. Skarn applies the same rule and rejects conflicts with `[binds]` and with other apps'
  grabs.

### 9.4 Store (`shortcuts/store.rs`)

`$XDG_CONFIG_HOME/skarn/global-shortcuts.toml`, written atomically (temp file + `rename`, mode
0600):

```toml
# Written by xdg-desktop-portal-skarn. Triggers use the [binds] chord syntax; "" = unassigned.
[apps."com.obsproject.Studio"]
"toggle-recording" = { description = "Toggle recording", trigger = "Super+Shift+R" }
"push-to-talk"     = { description = "Push to talk",     trigger = "" }
```

The store is re-read when its mtime changes (checked at CreateSession and before writes), so manual
edits made while no dialog is open are picked up. It lives in Skarn's config directory, but Skarn's
watcher only reacts to `config.toml` (`src/config/watch.rs:48`), so writes there trigger nothing.

---

## 10. FileChooser

### 10.1 Methods

`OpenFile`, `SaveFile` and `SaveFiles(handle, app_id, parent_window, title, options)` all run the
same flow:

1. Export the Request object. Build the `ChooserRequest` (§10.3) with `convert.rs`. Invalid options
   are dropped with a `warn`.
2. Resolve the binary: `$SKARN_FILE_CHOOSER`, then `<exe dir>/skarn-file-chooser`, then
   `$(SKARN_LIBEXECDIR)/skarn-file-chooser`. `$PATH` is never searched. If none exists, log
   "skarn-file-chooser not found" and return `(2, {})`.
3. Spawn it with `tokio::process::Command`:
   * stdin and stdout piped, stderr inherited (it lands in Skarn's log), `kill_on_drop(true)`,
     `process_group(0)`;
   * `pre_exec` sets `rustix::process::set_parent_process_death_signal(Some(Signal::Term))`;
   * the environment is inherited (`WAYLAND_DISPLAY`, `XDG_*`, `DISPLAY`). `WAYLAND_SOCKET` is
     already gone from our environment (§1.3).
4. Right after spawning, send
   `MediaCommand::DialogParent { id, pid: child.id(), parent_window, modal }`, which creates
   `skarn_portal_manager_v1.dialog_parent(new dialog, pid, parent_window, modal)`. Skarn applies it
   when a toplevel of that client PID maps, or retroactively if one is already mapped (§11.1).
5. Write the request JSON plus `\n` to stdin and close it. Read stdout to EOF with a 16 MiB limit,
   and wait for the exit, all inside `select!` with the Request cancel token:
   * **cancelled:** SIGTERM the child's process group, wait 1 s, then SIGKILL, and return
     `(1, {})`;
   * **exit:** parse the first non-empty stdout line as `ChooserResponse`.
6. Send `ReleaseDialogParent { id }`. Map the result (§10.4).

Concurrency: at most 16 live choosers; more requests return `(2, {})` with a log.

### 10.2 Result validation (`convert.rs`)

* **`response`:** `"ok"` → 0, `"cancelled"` → 1, anything else (or no response, a non-zero exit,
  or bad JSON) → 2, logged with the exit status.
* **`uris`:** each must parse with `url::Url::parse`, have scheme `file`, an empty host or
  `localhost`, and `to_file_path()` must give an absolute path. Invalid entries are dropped and
  logged at `warn` (only the scheme and length are logged, never the path).
  * OpenFile without `multiple` keeps at most the first URI.
  * SaveFile needs exactly 1 URI, otherwise response 2.
  * SaveFiles needs `uris.len() == files.len()`, otherwise response 2.
  * An `ok` with zero valid URIs becomes response 2.
* **`choices`:** each pair `(id, value)` must name a requested choice. The value must be one of its
  option ids, or `"true"`/`"false"` for a boolean choice. Unknown pairs are dropped.
* **`current_filter`:** an index into the request's (augmented) filter list. We return **our copy**
  of the `(sa(us))` tuple, never data echoed by the child.
* **`writable` (OpenFile only):** passed through if present.

### 10.3 JSON contract (`skarn-protocols` feature `file-chooser-ipc`, shared with the chooser crate)

The types live in `protocols/src/file_chooser_ipc.rs` behind an optional feature with serde and
serde_json dependencies. Both binaries use the same structs, and a golden-file test in `protocols`
pins the wire format. Rules:

* One JSON object per direction, on a single line, UTF-8, `\n` terminated.
* **Paths are `file://` URIs** (RFC 8089 percent-encoding), so non-UTF-8 paths survive.
* **File names** (SaveFiles `files`) are percent-encoded byte strings.
* Unknown fields are ignored (`#[serde(default)]`, no `deny_unknown_fields`).
* A different `version` major makes the child answer `"error"`.

```rust
#[derive(Serialize, Deserialize)] #[serde(rename_all = "snake_case")]
pub enum ChooserKind { Open, Save, SaveFiles }

#[derive(Serialize, Deserialize)]
pub struct ChooserRequest {
    pub version: u32,                      // 1
    pub kind: ChooserKind,
    pub app_id: String,                    // may be "" for host apps
    pub title: String,                     // may be ""; chooser picks a default ("Open File"/"Save File"/"Select Folder")
    pub accept_label: Option<String>,      // mnemonic "_" preserved
    pub modal: bool,                       // default true
    pub multiple: bool,                    // Open only
    pub directory: bool,                   // Open only: select folders
    pub filters: Vec<Filter>,              // app filters; current_filter appended if not already present
    pub current_filter: Option<usize>,     // index into filters
    pub choices: Vec<Choice>,
    pub current_name: Option<String>,      // Save
    pub current_folder: Option<String>,    // file:// URI
    pub current_file: Option<String>,      // Save: file:// URI of the existing file
    pub files: Vec<String>,                // SaveFiles: percent-encoded names
}
#[derive(Serialize, Deserialize)] pub struct Filter { pub name: String, pub patterns: Vec<Pattern> }
#[derive(Serialize, Deserialize)] #[serde(rename_all = "snake_case")]
pub enum Pattern { Glob(String), Mime(String) }              // D-Bus (u,s): 0 = glob, 1 = mime
#[derive(Serialize, Deserialize)]
pub struct Choice { pub id: String, pub label: String, pub options: Vec<ChoiceOption>, pub default: String }
// options empty => boolean checkbox, default "true"/"false" (or "" = false)
#[derive(Serialize, Deserialize)] pub struct ChoiceOption { pub id: String, pub label: String }

#[derive(Serialize, Deserialize)]
pub struct ChooserResponse {
    pub version: u32,                      // 1
    pub response: ChooserOutcome,          // "ok" | "cancelled" | "error"
    #[serde(default)] pub uris: Vec<String>,
    #[serde(default)] pub choices: Vec<(String, String)>,
    #[serde(default)] pub current_filter: Option<usize>,
    #[serde(default)] pub writable: Option<bool>,
    #[serde(default)] pub error: Option<String>,   // human-readable, logged
}
#[derive(Serialize, Deserialize)] #[serde(rename_all = "snake_case")]
pub enum ChooserOutcome { Ok, Cancelled, Error }
```

Conversion from D-Bus:

| D-Bus key | Type | JSON |
|-----------|------|------|
| `accept_label` | `s` | `accept_label` |
| `modal` | `b` | `modal` (default true) |
| `multiple` | `b` | `multiple` |
| `directory` | `b` | `directory` |
| `filters` | `a(sa(us))` | `filters` |
| `current_filter` | `(sa(us))` | Appended to `filters` if not equal to an entry; its index goes to `current_filter`. With an empty `filters` list it becomes the only filter, which applies it unconditionally, as the spec says. |
| `choices` | `a(ssa(ss)s)` | `choices` |
| `current_name` | `s` | `current_name` |
| `current_folder` | `ay` | Strip the trailing NUL, `OsString::from_vec`, then `Url::from_file_path`. Non-absolute paths are dropped. |
| `current_file` | `ay` | Same as `current_folder`. |
| `files` | `aay` | Strip NULs and percent-encode. |

Contract for the chooser: it writes exactly one response and exits 0. It handles "replace
existing?" for Save and unique names for SaveFiles itself, returning one URI per requested name in
order. It exits promptly on SIGTERM.

### 10.4 Results

| Method | `(response, results)` on success |
|--------|----------------------------------|
| OpenFile | `(0, {"uris": as, "choices"?: a(ss), "current_filter"?: (sa(us)), "writable"?: b})` |
| SaveFile | `(0, {"uris": as[1], "choices"?, "current_filter"?})` |
| SaveFiles | `(0, {"uris": as[n], "choices"?})` |

---

## 11. What I need from other subsystems

### 11.1 `skarn_portal_v1` (owned by the UI/protocol designer; this is my requirement list)

These are the requests and events the daemon uses; names are suggestions. The manager global is
advertised only to the privileged portal client, so it needs no per-request checks. Sketch:

```xml
<protocol name="skarn_portal_v1">
  <interface name="skarn_portal_manager_v1" version="1">
    <event name="capabilities">                   <!-- sent once on bind, before any other event -->
      <arg name="flags" type="uint" enum="capability"/>  <!-- picker|workspace|shortcuts|dialog_parent|cursor_sessions -->
    </event>
    <request name="ready"/>                       <!-- portal owns its bus name; Skarn may run [general] startup -->
    <request name="get_output_identity">
      <arg name="id" type="new_id" interface="skarn_portal_output_identity_v1"/>
      <arg name="output" type="object" interface="wl_output"/>
    </request>
    <request name="create_workspace_source">
      <arg name="source" type="new_id" interface="ext_image_capture_source_v1"/>
    </request>
    <request name="pick_sources">
      <arg name="picker" type="new_id" interface="skarn_portal_picker_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="parent_window" type="string"/>   <!-- raw portal window identifier, "" if none -->
      <arg name="source_types" type="uint"/>      <!-- 1 monitor (+ workspace), 2 window -->
      <arg name="flags" type="uint"/>             <!-- multiple | cursor_default_visible | remember_default -->
      <arg name="persist_mode" type="uint"/>      <!-- 0: no "Remember" toggle, 1: transient label, 2: persistent -->
    </request>
    <request name="dialog_parent">
      <arg name="dialog" type="new_id" interface="skarn_portal_dialog_v1"/>
      <arg name="pid" type="int"/>                <!-- toplevels of clients with this SO_PEERCRED pid -->
      <arg name="parent_window" type="string"/>   <!-- "wayland:<xdg-foreign handle>" | "x11:<hex xid>" | "" -->
      <arg name="modal" type="uint"/>
    </request>
    <request name="register_shortcut">
      <arg name="shortcut" type="new_id" interface="skarn_portal_shortcut_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="shortcut_id" type="string"/>
      <arg name="trigger" type="string"/>         <!-- Skarn chord syntax -->
    </request>
    <request name="shortcuts_dialog">
      <arg name="dialog" type="new_id" interface="skarn_portal_shortcuts_dialog_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="parent_window" type="string"/>
      <arg name="mode" type="uint"/>              <!-- 0 bind (consent + assign new), 1 configure -->
    </request>
    <request name="destroy" type="destructor"/>
  </interface>

  <interface name="skarn_portal_output_identity_v1" version="1">
    <event name="identity">                       <!-- stable across reboots -->
      <arg name="connector" type="string"/>       <!-- "DP-1" -->
      <arg name="make" type="string"/>            <!-- EDID PNP id, e.g. "DEL" -->
      <arg name="model" type="string"/>           <!-- EDID product code hex or monitor name -->
      <arg name="serial" type="string"/>          <!-- EDID 0xFF descriptor, else serial number, else "" -->
    </event>
    <request name="destroy" type="destructor"/>
  </interface>

  <interface name="skarn_portal_picker_v1" version="1">
    <request name="preselect_output"><arg name="output" type="object" interface="wl_output"/></request>
    <request name="preselect_toplevel"><arg name="toplevel" type="object" interface="ext_foreign_toplevel_handle_v1"/></request>
    <request name="preselect_workspace"/>
    <request name="show"/>                        <!-- after preselects -->
    <request name="destroy" type="destructor"/>   <!-- also cancels a visible picker -->
    <event name="selected_output"><arg name="output" type="object" interface="wl_output"/></event>
    <event name="selected_toplevel">
      <arg name="toplevel" type="object" interface="ext_foreign_toplevel_handle_v1"/>
      <arg name="logical_width" type="int"/><arg name="logical_height" type="int"/>
    </event>
    <event name="selected_workspace"/>
    <event name="done"><arg name="flags" type="uint"/></event>   <!-- cursor_visible | remember -->
    <event name="cancelled"/>
  </interface>

  <interface name="skarn_portal_dialog_v1" version="1">
    <request name="destroy" type="destructor"/>
  </interface>

  <interface name="skarn_portal_shortcut_v1" version="1">
    <event name="activated">
      <arg name="tv_sec_hi" type="uint"/><arg name="tv_sec_lo" type="uint"/><arg name="tv_nsec" type="uint"/>
      <arg name="activation_token" type="string"/>  <!-- "" until Skarn has xdg-activation -->
    </event>
    <event name="deactivated">
      <arg name="tv_sec_hi" type="uint"/><arg name="tv_sec_lo" type="uint"/><arg name="tv_nsec" type="uint"/>
    </event>
    <event name="rejected"><arg name="reason" type="uint"/></event>  <!-- invalid | conflict | reserved -->
    <request name="destroy" type="destructor"/>
  </interface>

  <interface name="skarn_portal_shortcuts_dialog_v1" version="1">
    <request name="add_shortcut">
      <arg name="shortcut_id" type="string"/><arg name="description" type="string"/>
      <arg name="preferred_trigger" type="string"/><arg name="current_trigger" type="string"/>
    </request>
    <request name="show"/>
    <request name="destroy" type="destructor"/>
    <event name="assigned"><arg name="shortcut_id" type="string"/><arg name="trigger" type="string"/></event>
    <event name="done"/>
    <event name="cancelled"/>
  </interface>
</protocol>
```

Semantics I rely on:

* Picker results reference the **portal's own** `wl_output` and
  `ext_foreign_toplevel_handle_v1` proxies. Skarn sends a handle's creation event before any event
  that references it.
* Destroying a picker or dialog before `done`/`cancelled` cancels it.
* Several pickers may be requested concurrently; Skarn may queue them.
* Shortcut activation times are CLOCK_MONOTONIC, converted by the portal to ms (`u64`).

The `skarn-protocols` crate (feature `client`) provides the wayland-scanner client bindings.

### 11.2 Skarn compositor

* **Spawn and restart** the portal as in §3.1, and mark its client privileged. **Deviation D2:**
  the environment export may stay in the portal (§3.4). Defer `[general] startup` until `ready`
  (≤ 2 s).
* **`ext-image-capture-source-v1` + `ext-image-copy-capture-v1`:**
  * `dmabuf_device` + `dmabuf_format` with the modifiers the renderer can **render into**
    (`Bind::supported_formats`, COLOR_ATTACHMENT). **Never** `DRM_FORMAT_MOD_INVALID`.
  * `shm_format` at least ARGB8888 and XRGB8888.
  * Send `ready` **only after the GPU copy has completed** (wait on the exported sync fd). PipeWire
    consumers read immediately and the portal does not use `SPA_META_SyncTimeline`.
  * Full damage on the first frame, then real damage.
  * `presentation_time` in CLOCK_MONOTONIC.
  * Deliver output content upright (`transform` = `NORMAL`): consumers largely ignore
    VideoTransform.
  * Captured content is SDR sRGB, also from HDR outputs (tone-mapped).
  * Resend constraints + `done` on size change and fail the in-flight frame with
    `buffer_constraints`.
  * Honour `paint_cursors`.
  * Send `stopped` when a source disappears or the user revokes sharing.
  * Import our `zwp_linux_buffer_params_v1.create` (non-immediate) buffers as render targets and
    answer `failed` rather than erroring.
* **`ext-foreign-toplevel-list-v1`** for every window, X11 included, with stable identifiers.
  Smithay 0.7 provides `wayland::foreign_toplevel_list`.
* **Cursor sessions** (`create_pointer_cursor_session`), and the `cursor_sessions` capability bit,
  for WP-P10.
* **Output identity:** `parse_edid` (`src/backend/scanner.rs:421`) must also extract the serial,
  from bytes 12–15 and the `0xFF` display descriptor. Today `EdidInfo` (`:362-377`) has none.
* **Dialog parenting:**
  * `dialog_parent(pid, …)` needs the client PID, which Skarn already reads with `SO_PEERCRED`
    (`src/state.rs:103-108`).
  * `wayland:` handles need `zxdg_exporter_v2`/`zxdg_importer_v2` (Smithay 0.7
    `wayland::xdg_foreign`); `x11:` handles are resolved through the XWM.
* **Global shortcuts:** intercept registered chords in the keyboard filter
  (`src/input.rs:135-160`), after Skarn's own binds, then press → `activated`, release →
  `deactivated`. Swallow both halves as `[binds]` does, and reject conflicts and bare keys.
* **Dev switch (optional):** `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` exposes the privileged globals to
  every client, with a loud warning, so `xdg-desktop-portal-skarn --dev debug …` works from a
  terminal.

### 11.3 skarn-file-chooser

It follows §10.3: one request on stdin, one response on stdout, exit 0, prompt exit on SIGTERM, a
single process, and its Wayland connection made by the process whose PID we pass. The iced app
needs no parent handling; Skarn does it through `dialog_parent`.

---

## 12. Security

1. **Consent gate:**
   * Screen and window content leave Skarn only through capture sessions, which only the
     privileged portal can create.
   * The portal creates them after the compositor-drawn picker returns a selection, or after a
     restore of data that a previous consent produced.
   * GlobalShortcuts grabs exist only after the compositor-drawn consent dialog.
2. **Sender check (§6.4):** only the process that owns `org.freedesktop.portal.Desktop` can drive
   the impl interfaces. A host app therefore cannot call `SelectSources` with forged
   `restore_data` and capture silently.
   * Residual risk: host processes run as the user and could impersonate the frontend while it is
     not running. That is the usual same-UID boundary.
   * No `AllowReplacement` on our name (§3.3).
3. **restore_data** is bound to the app id, decoded strictly with size limits (§7.9.2), and never
   logged.
4. **FileChooser:**
   * The binary path never comes from `$PATH` (§10.1).
   * The child cannot outlive the portal (`PDEATHSIG`, `kill_on_drop`).
   * Output is size-capped, URIs are re-validated as `file://` absolute paths (the frontend also
     filters, F11), and choices and filters are validated against the request.
5. **Shortcuts:** the portal refuses bare-key triggers except function and media keys (§9.3);
   Skarn enforces the same and resolves conflicts; the store file is 0600.
6. **Resources:** input caps on option sizes, source counts (16), shortcuts (64) and concurrent
   choosers (16). PipeWire buffers are bounded (≤ 8 per stream).
7. **Logging:** file paths, window titles and trigger keys only at `debug`. App ids, handles and
   response codes at `info`.

---

## 13. Error handling, logging, robustness

### 13.1 Logging (`logging.rs`, mirrors Skarn's `main.rs:144-232`)

* tracing layers:
  * journald with syslog identifier `xdg-desktop-portal-skarn`
    (`journalctl --user -t xdg-desktop-portal-skarn`);
  * a daily file `$XDG_STATE_HOME/skarn/portal.<date>.log` with a `portal.log` symlink, in the
    same directory as Skarn's logs;
  * stderr, compact, only when stderr is a TTY or `SKARN_PORTAL_LOG_STDERR=1`. Otherwise stderr is
    Skarn's captured pipe and would duplicate the records.
* Filter `RUST_LOG`, default `info,xdg_desktop_portal_skarn=debug`.
* A panic hook logs through tracing and then calls the default hook, whose stderr output lands in
  Skarn's log.
* PipeWire's own logs are controlled with `PIPEWIRE_DEBUG`.

Every D-Bus method logs one `info` line at completion:
`method=Start app_id=… handle=… response=0 streams=2 restored=true dur_ms=…`. Every cast logs its
negotiated format, modifier, buffer count and size at `info`, and frames at `trace`.

### 13.2 Error types

`thiserror` enums per module (`CastError`, `ChooserError`, `StoreError`, `EnvError`). No `unwrap`
on external input. Media-thread panics are caught at the thread boundary (`catch_unwind` around the
loop), which sends `Fatal` and exits 1 so Skarn restarts us.

### 13.3 Stale sessions after a crash (`runtime_state.rs`)

`$XDG_RUNTIME_DIR/xdg-desktop-portal-skarn/sessions` holds the open session paths, one per line,
rewritten atomically on every create and close. At startup, after the name is acquired, the daemon
emits `org.freedesktop.impl.portal.Session.Closed` on each listed path and clears the file. The
frontend's impl-session proxies follow name-owner changes, so a `Closed` from the new instance
reaches them and the apps learn their session is gone.

---

## 14. Packaging and install

`data/skarn.portal`:

```ini
[portal]
DBusName=org.freedesktop.impl.portal.desktop.skarn
Interfaces=org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;org.freedesktop.impl.portal.FileChooser;
```

`data/skarn-portals.conf`:

```ini
[preferred]
default=gtk
org.freedesktop.impl.portal.ScreenCast=skarn
org.freedesktop.impl.portal.GlobalShortcuts=skarn
org.freedesktop.impl.portal.FileChooser=skarn
# gtk.portal on this machine does not implement Screenshot/RemoteDesktop/Secret; add e.g.
# org.freedesktop.impl.portal.Secret=gnome-keyring if a secret backend is installed.
```

`data/skarn.desktop` goes to `share/wayland-sessions/`: `Name=Skarn`, `Exec=skarn`,
`Type=Application`, `DesktopNames=skarn`. Display managers export `XDG_CURRENT_DESKTOP` from
`DesktopNames`. When launched from a TTY, Skarn sets it itself.

**No D-Bus `.service` file and no systemd unit.** The daemon must be spawned by Skarn to receive
the privileged socket. An activation stub would start an unprivileged instance, or race the real
one for the name. Without a service file the frontend's proxy creation simply finds no owner, which
§3.4 handles.

`Makefile` (repo root; shared with the other subsystems):

```make
PREFIX     ?= /usr/local
BINDIR     ?= $(PREFIX)/bin
LIBEXECDIR ?= $(PREFIX)/lib
DATADIR    ?= $(PREFIX)/share
CARGO      ?= cargo

build:
	SKARN_LIBEXECDIR=$(LIBEXECDIR) $(CARGO) build --release --workspace
install: build
	install -Dm755 target/release/skarn                    $(DESTDIR)$(BINDIR)/skarn
	install -Dm755 target/release/xdg-desktop-portal-skarn $(DESTDIR)$(LIBEXECDIR)/xdg-desktop-portal-skarn
	install -Dm755 target/release/skarn-file-chooser       $(DESTDIR)$(LIBEXECDIR)/skarn-file-chooser
	install -Dm644 data/skarn.portal       $(DESTDIR)$(DATADIR)/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf $(DESTDIR)$(DATADIR)/xdg-desktop-portal/skarn-portals.conf
	install -Dm644 data/skarn.desktop      $(DESTDIR)$(DATADIR)/wayland-sessions/skarn.desktop
install-user:   # development: portal routing files only, no root needed (x-d-p reads $XDG_DATA_HOME)
	install -Dm644 data/skarn.portal       $(HOME)/.local/share/xdg-desktop-portal/portals/skarn.portal
	install -Dm644 data/skarn-portals.conf $(HOME)/.local/share/xdg-desktop-portal/skarn-portals.conf
uninstall: ...
check:
	$(CARGO) test --workspace
```

`SKARN_LIBEXECDIR` is read by `build.rs` in both `skarn` and `portal` and exposed as
`env!("SKARN_LIBEXECDIR")`, default `/usr/lib`. Packagers on Arch use `PREFIX=/usr
LIBEXECDIR=/usr/lib`; Fedora/Debian style uses `LIBEXECDIR=/usr/libexec`. In a dev tree, both
binaries find their siblings in `target/<profile>/` first.

---

## 15. Testing

### 15.1 Unit tests (`cargo test -p xdg-desktop-portal-skarn`)

* `screencast/restore.rs`:
  * encode/decode round trip, and the signature is `(suv)`;
  * wrong vendor or version, oversized input, missing fields and wrong types all give `None`;
  * app id binding.
* `media/restore_match.rs`: a synthetic `Model`, covering
  * serial match across a connector change;
  * two identical monitors with different serials;
  * two identical monitors without serials (connector fallback);
  * a monitor replaced by the same model with another serial (no match);
  * a window matched by identifier, then by title, then by unique app id;
  * two windows of one app with a changed title (no match);
  * a duplicate resolution being rejected.
* `pipewire/params.rs`:
  * serialise every pod, parse it back with `Pod::from_bytes` + `find_prop`, and assert the
    `DONT_FIXATE|MANDATORY` flags, the modifier choice contents and the absence of `INVALID`;
  * the fixated pod has `MANDATORY` only;
  * the Buffers dataType flags for dmabuf and for shm.
* `pipewire/formats.rs`: the table is a bijection, and the wl_shm special codes 0/1 map correctly.
* `capture/buffers.rs`: damage accumulation across 3 slots; the 16-rect overflow merge.
* `capture/pacing.rs`: pacing and the 250 ms throttle, with an injected clock.
* `capture/dmabuf.rs`: `dev_t` → render node against a fake sysfs root (a tempdir).
* `shortcuts/trigger.rs`: the conversion table and the policy (bare keys, NUM).
* `shortcuts/store.rs`: TOML round trip, atomic write, mtime reload.
* `file_chooser/convert.rs`:
  * every option type, including a non-UTF-8 `current_folder` (a percent-encoded URI);
  * `current_filter` not in the list, and the empty-list case;
  * response validation (bad schemes, relative paths, count mismatches, unknown choices).
* `session_env.rs`: parsing `/proc/<pid>/stat` (names with spaces and parentheses) and `environ`,
  plus the staleness predicate.

### 15.2 D-Bus integration tests without a compositor (`portal/tests/`)

`tests/common/mod.rs`:

1. Start a private bus with `dbus-daemon --session --nofork --print-address=1
   --address=unix:dir=<tempdir>` (the binary is present).
2. Run the portal's `dbus_main` with an injected `zbus::Connection`, `--allow-any-sender`, and a
   **fake media thread**: a calloop loop in a thread that answers `MediaCommand`s from a script.
   * `Pick` returns selections or `Cancelled`.
   * `StartCasts` returns fake `StreamInfo`s.
   * The fake can emit `CastEnded` and shortcut events.
3. Call the impl interfaces directly with zbus proxies.

Scenarios:

* The name is claimed, and the properties are `AvailableSourceTypes=3`, `version=6` and
  GlobalShortcuts `version=2`.
* `Request.Close` during a pending `Start` returns `(1, {})`, sends `CancelPick`, and removes the
  Request object.
* `Session.Close` returns promptly and sends `StopCasts`. `CastEnded` of the last cast emits
  `Session.Closed` and removes the object.
* A restore that matches sends no `Pick`, and the results carry `restore_data` and
  `persist_mode`. A restore that does not match sends `Pick` with preselection. "Remember" off
  gives `persist_mode` 0 and no `restore_data`.
* The sender check rejects a second connection when `--allow-any-sender` is off.
* GlobalShortcuts:
  * bind of new shortcuts → the dialog, then `RegisterShortcut`;
  * binding again with known ids opens no dialog;
  * two sessions of the same app get one registration and a fan-out of `Activated` to both;
  * closing one session keeps the registration, and closing the last one unregisters;
  * `ConfigureShortcuts` → `ShortcutsChanged`.
* FileChooser with fake chooser scripts (`SKARN_FILE_CHOOSER=tests/fixtures/chooser-*.sh`): ok,
  cancelled, garbage output, a non-zero exit, a hang plus `Request.Close` (the process is gone
  within 2 s), and non-file URIs being filtered.

### 15.3 Live tests inside a Skarn session (manual, in each WP's test plan)

* **Routing:** stop the frontend with `systemctl --user stop xdg-desktop-portal`, then run
  `/usr/lib/xdg-desktop-portal --replace --verbose`. The log must contain "Using skarn.portal for
  org.freedesktop.impl.portal.ScreenCast (interface specific config)". Check that
  `busctl --user introspect org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop org.freedesktop.portal.ScreenCast`
  shows `version 6`.
* **ScreenCast through the real frontend:**
  `cargo run -p xdg-desktop-portal-skarn --example screencast -- --types monitor,window --cursor embedded --persist 2`
  (an ashpd client). It prints the node ids and the restore token, then runs
  `gst-launch-1.0 pipewiresrc fd=<OpenPipeWireRemote fd> path=<node> ! videoconvert ! autovideosink`.
  Re-running with `--restore <token>` must skip the picker.
* **DMA-BUF:**
  * `pw-dump <node>` shows `VideoFormat` with a `modifier`;
  * the log shows the fixated modifier (block-linear for EGL consumers, LINEAR for
    LINEAR-only consumers);
  * `SKARN_PORTAL_FORCE_SHM=1` still streams.
* **Apps:**
  * OBS "Screen Capture (PipeWire)": the cursor toggle; the restore token after an OBS restart and
    after a reboot (EDID match); window capture while resizing (renegotiation throttle).
  * Firefox and Chromium: `getDisplayMedia` test pages for monitor, window and workspace.
* **GlobalShortcuts:** `--example shortcuts` binds `Super+Shift+F9`; pressing it prints
  `Activated`/`Deactivated`.
* **FileChooser:** `--example file_chooser open|save|save-files`; a GTK4 app with
  `GDK_DEBUG=portals`; Firefox with `widget.use-xdg-desktop-portal.file-picker=1`.
* **Robustness:**
  * `pkill -9 -f xdg-desktop-portal-skarn` during a cast: Skarn restarts it, and the example
    client receives `Session.Closed`;
  * `systemctl --user restart pipewire` during a cast: the session is closed, and a new Start
    works;
  * unplug the captured output: `Closed`.

---

## 16. Work packages (ordered)

The external prerequisites, named by the IDs used in `depends_on`:

| ID | Prerequisite |
|----|--------------|
| `EXT-WORKSPACE` | root workspace plus the `skarn-protocols` crate with `skarn_portal_v1` client bindings |
| `EXT-PORTAL-PROTO` | the §11.1 requests implemented in Skarn |
| `EXT-CAPTURE` | Skarn capture protocols and ext-foreign-toplevel-list (§11.2) |
| `EXT-SPAWN` | Skarn spawns the portal (§3.1) |
| `EXT-CURSOR-SESSIONS` | Skarn cursor sessions |
| `EXT-CHOOSER` | the iced chooser |

Every WP ends with `cargo test --workspace` and `cargo clippy -p xdg-desktop-portal-skarn`
passing.

| WP | Title | Files | Depends on | Test plan |
|----|-------|-------|------------|-----------|
| **P1** | Crate skeleton, CLI, logging, paths, lifecycle shell | `portal/Cargo.toml`, `portal/build.rs`, `portal/src/{main,cli,logging,paths}.rs`, root `Cargo.toml` (members) | EXT-WORKSPACE | Unit tests: CLI parsing, log filter fallback, chooser path resolution with a temp exe dir. Manual: `--help`; the binary exits 1 with a clear message when `WAYLAND_SOCKET` is missing. |
| **P2** | D-Bus core: name, Request/Session objects, sender check, options, media API types, private-bus harness | `portal/src/dbus/{mod,request,session,sender,options}.rs`, `portal/src/media/api.rs`, `portal/tests/common/mod.rs`, `portal/tests/dbus_core.rs` | P1 | Private-bus tests: name claim and `Exists` retry, Request.Close cancels a dummy long method, Session.Close and Closed emission, sender rejection, lenient option parsing. |
| **P3** | Session integration and packaging | `portal/src/session_env.rs`, `data/{skarn.portal,skarn-portals.conf,skarn.desktop}`, `Makefile`, README portal section | P2 | Unit: `/proc` parsing and the staleness predicate. Manual: `busctl --user call org.freedesktop.systemd1 /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager ShowEnvironment` shows the variables; a pre-started x-d-p is restarted and logs skarn routing; `make install DESTDIR=/tmp/x` file list. |
| **P4** | Media thread: Wayland connect, globals, model, skarn_portal manager and identity, PipeWire loop source, command channel, `debug model` | `portal/src/media/{mod,wayland,model,skarn_portal}.rs`, `portal/src/pipewire/mod.rs` | P2, EXT-PORTAL-PROTO (identity), EXT-SPAWN | Unit: model updates (output add/remove, toplevel title changes). Live: `debug model` (spawned by Skarn, or `--dev`) lists outputs with identity/logical geometry/refresh and toplevels; killing Skarn makes the portal exit 0. |
| **P5** | Capture engine with shm buffers, frames, damage, pacing, failures; `debug capture` | `portal/src/capture/{mod,constraints,frame,buffers,shm,pacing}.rs`, `portal/src/debug.rs` | P4, EXT-CAPTURE | Unit: constraints batching, damage accumulation and overflow, pacing and throttle. Live: `debug capture --output DP-1 --frames 5 --out /tmp/f.ppm`; the image matches the screen; a static screen produces no frames after the first; `--cursor` embeds the cursor. |
| **P6** | PipeWire streams: formats table, EnumFormat/Buffers/Meta pods, MemFd buffers, metas, node id + serial, renegotiation, `debug stream` | `portal/src/pipewire/{stream,params,formats,meta}.rs`, changes in `capture/mod.rs` | P5 | Unit: pod round trips and flags, formats bijection. Live: `debug stream --output DP-1`, then `gst-launch-1.0 pipewiresrc path=<id> ! videoconvert ! autovideosink` plays; `pw-dump` shows the format; resizing a captured window renegotiates about 4 times per second; the logs show the header seq increasing. |
| **P7** | DMA-BUF path: GbmDevices, probe cache, alloc ladder, DONT_FIXATE fixation, linux-dmabuf non-immediate buffers, shm fallback | `portal/src/capture/dmabuf.rs`, changes in `pipewire/{stream,params}.rs`, `capture/buffers.rs` | P6 | Unit: dev_t → node (fake sysfs), ladder order with a mocked allocator trait. Live on NVIDIA: `pw-dump` shows modifier `0x0300000000606014` with an OBS consumer; a LINEAR-only consumer (gst `video/x-raw(memory:DMABuf)` with `drm-format=XR24:0x0`) gets LINEAR; `SKARN_PORTAL_FORCE_SHM=1` still works; a forced import failure (env `SKARN_PORTAL_TEST_FAIL_IMPORT=1`) falls back to shm without disconnecting. |
| **P8** | ScreenCast D-Bus interface: sessions, SelectSources, Start, picker client, stream props, teardown, `examples/screencast.rs` | `portal/src/screencast/{mod,session,start}.rs`, picker in `media/skarn_portal.rs`, `portal/examples/screencast.rs`, `portal/tests/screencast.rs` | P2, P7, EXT-PORTAL-PROTO (picker, workspace) | Private-bus tests with fake media (all §15.2 ScreenCast scenarios). Live: the ashpd example through the real frontend for monitor, window, workspace and multiple; the cursor toggle; unplugging a monitor closes the session. |
| **P9** | Restore data: codec, matching, preselection, remember toggle, persist semantics | `portal/src/screencast/restore.rs`, `portal/src/media/restore_match.rs`, changes in `start.rs` | P8 | Unit: codec and the full matching matrix (§15.1). Live: OBS restart restores without the picker; after a reboot the monitor is matched by EDID; moving the monitor to another port still matches; transient mode works within the app's lifetime only. |
| **P10** | Metadata cursor mode | `portal/src/capture/cursor.rs`, changes in `pipewire/{params,meta}.rs`, `capture/mod.rs`, `screencast/mod.rs` (property 7) | P7, EXT-CURSOR-SESSIONS | Unit: meta size and layout, bitmap copy. Live: OBS PipeWire source with the "Show cursor" toggle on/off; cursor movement over a static screen updates through cursor-only buffers in OBS and Chromium; if a consumer misbehaves, keep 3 and document it. |
| **P11** | GlobalShortcuts backend | `portal/src/shortcuts/{mod,store,trigger,registry}.rs`, shortcut and dialog proxies in `media/skarn_portal.rs`, `portal/examples/shortcuts.rs`, `portal/tests/shortcuts.rs` | P2, P4, EXT-PORTAL-PROTO (shortcuts) | Unit: triggers, store. Private-bus tests (§15.2). Live: the ashpd example binds a shortcut through the Skarn dialog, activation and deactivation arrive, the assignment persists across app and portal restarts, and a conflict with `[binds]` produces `ShortcutsChanged`. |
| **P12** | FileChooser backend + shared IPC types | `protocols/src/file_chooser_ipc.rs` (+ feature, golden test), `portal/src/file_chooser/{mod,convert,child}.rs`, dialog-parent proxy in `media/skarn_portal.rs`, `portal/examples/file_chooser.rs`, `portal/tests/file_chooser.rs`, `portal/tests/fixtures/chooser-*.sh` | P2, P4, EXT-PORTAL-PROTO (dialog_parent); EXT-CHOOSER for live only | Unit: conversions and validation. Private-bus tests with fake chooser scripts. Live: GTK4 `GDK_DEBUG=portals` and Firefox open, save and save-files dialogs; the dialog is parented and modal to the app window; Request.Close kills the chooser. |
| **P13** | Robustness and tools: stale session reaping, PipeWire reconnect, graceful shutdown, `permissions list/revoke` subcommand, docs | `portal/src/runtime_state.rs`, `portal/src/main.rs`, `portal/src/cli.rs`, `docs/ARCHITECTURE.md` (portal section), `README.md` | P8, P11, P12 | Live: kill -9 the portal during a cast (the client gets Closed after the restart); restart pipewire during a cast; `permissions revoke <app>` makes the next Start show the picker. |

---

## 17. Risks and open points

* **Frontend started before the backend.** It captures version 0 (F3). §3.4 mitigates this with
  the restart, which relies on systemd. Without systemd the user must restart the frontend; the
  portal logs exact instructions.
* **Restart side effects.** Restarting x-d-p at Skarn start also retargets a second concurrent
  graphical session of the same user.
* **NVIDIA GBM quirks.** LINEAR needs empty flags, and 10-bit is impossible (verified). Future
  drivers may change this, so the probe cache and allocation ladder decide at runtime.
* **Readiness of `ready`.** If Skarn signals `ready` before the GPU copy has finished, consumers
  see torn or garbage frames. This is a hard requirement on the capture implementation (§11.2).
* **Cursor-only buffers.** The `chunk.size == 0` convention for Metadata cursor-only updates is
  widely assumed (Mutter, OBS) but must be verified per consumer (WP-P10 gate).
* **Resize renegotiation.** Frequent renegotiation during window resizes may upset some consumers.
  It is throttled to 4/s.
* **Request.Close race.** zbus runs one task per call, so a `Request.Close` could theoretically
  arrive before the Request object is exported. It is mitigated by exporting first on a
  current-thread runtime and is harmless if it happens (F5).
* **PID-based dialog parenting.** It assumes the chooser's Wayland connection is made by the
  spawned PID (true for iced/winit, a single process).
* **Host apps without an app id.** They cannot use GlobalShortcuts (frontend rule F10), and their
  restore data is bound to `""`.
* **pipewire-rs 0.10 API churn.** The crate is pinned. The design uses the raw `pw_buffer` API
  because `Buffer<'_>` queues on drop, which does not fit asynchronous captures.
