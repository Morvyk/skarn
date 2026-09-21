# 02 — Compositor-drawn UI and the private protocol `skarn_portal_v1`

Designer scope: (a) the private protocol `skarn_portal_v1` (full XML below, owned here), the
privileged-client mechanism (spawning the portal over `WAYLAND_SOCKET`, supervision, restart,
environment export, startup gating), dialog parenting (in-tree xdg-foreign, dialog clients,
transient-window policy) and the compositor side of global shortcuts; (b) the compositor-drawn
overlays: a small retained widget kit in `src/ui/`, the screencast picker and the global-shortcuts
dialog, their input grabs, rendering, live thumbnails and HiDPI/HDR behaviour.

Everything is grounded in Skarn at `e871593` ("Keep windows resizable without a border"); `file:line`
references are to that commit. The protocol XML was compiled with wayland-scanner 0.31.11 for both
the server (wayland-server 0.31.14) and the client (wayland-client 0.31.15) side and exercised in
an in-process probe (privileged/unprivileged `can_view`, fd passing, a `new_id` of
`ext_image_capture_source_v1`, cross-interface enums, nullable strings): see §3.6.

This document was reconciled with the other three designs written in parallel
(`01-compositor-capture.md`, `03-portal-daemon.md`, `04-iced-file-chooser.md`). Where they proposed
protocol shapes, §3.7 lists what was adopted and what was changed, and why.

---

## 0. Summary of decisions

| # | Decision |
|---|----------|
| U1 | **One privileged client.** Skarn creates a `UnixStream::pair()`, inserts one end with `ClientState { role: ClientRole::Portal, .. }` and spawns `xdg-desktop-portal-skarn` with the other end as `WAYLAND_SOCKET=<fd>`. `skarn_portal_manager_v1` is a normal global whose `GlobalDispatch::can_view` returns true only for `ClientRole::Portal` (verified in the probe). No listening socket, no pid checks. |
| U2 | **Supervision like XWayland.** A pidfd (`rustix::process::pidfd_open`) in calloop detects exit; a calloop `Ping` in `ClientState` detects a Wayland disconnect (the process is then SIGTERMed). Restart with 1 s·2ⁿ backoff (cap 30 s), at most 5 restarts in 60 s; exit codes 2 (no session bus) and 3 (name owned by another instance) are not restarted. `[general] portal = true` (default) controls it; `SKARN_PORTAL=<path>` overrides the binary. |
| U3 | **Environment export is decided by Skarn, executed by the portal.** Skarn sends `export_environment(name, value)` batches (WAYLAND_DISPLAY, XDG_CURRENT_DESKTOP=skarn, XDG_SESSION_DESKTOP=skarn, XDG_SESSION_TYPE=wayland; later DISPLAY when XWayland is ready, XCURSOR_* on config change); the portal applies them through `UpdateActivationEnvironment` and systemd `SetEnvironment` (it already holds a zbus connection; Skarn keeps no D-Bus client). When the portal is disabled or cannot be spawned, Skarn falls back to spawning `dbus-update-activation-environment --systemd K=V…`. `[general] startup` commands run after the portal's `ready` request or after 2 s. |
| U4 | **Picker results are names, not objects.** `selected_output(name)`, `selected_toplevel(identifier, w, h)`, `selected_workspace()`. The portal turns them into sources through the standard managers (it holds the `wl_output`s and toplevel handles); only the workspace source is created through `skarn_portal_manager_v1.create_workspace_source`. |
| U5 | **Mechanism in Skarn, policy in the portal, for global shortcuts.** Skarn provides grabs (`register_shortcut` → `registered`/`rejected`, `activated`/`deactivated`) and a consent/assignment dialog (`create_shortcuts_dialog` → `assigned…done`/`cancelled`). The portal keeps the per-app store, decides when the dialog is needed and fans activations out to sessions. Skarn's `[binds]` and VT switching always win; bare keys other than F1–F24/XF86 are refused; conflicts are refused, never resolved silently. |
| U6 | **Dialog parenting by socket, not by pid.** `create_dialog_client(socket fd, parent_window, flags)` inserts the portal-provided socket as a new *unprivileged* client (`ClientRole::PortalDialog`); every toplevel of that client is a transient child of the resolved parent (centred over it, stacked above it — also above a fullscreen parent —, modal focus redirect). winit 0.30.13 honours `WAYLAND_SOCKET` (verified). |
| U7 | **xdg-foreign in tree.** Smithay 0.7's `XdgForeignState` keeps its handle table private (`smithay-0.7.0/src/wayland/xdg_foreign/mod.rs:55,95-99`), so `wayland:HANDLE` cannot be resolved through it. `src/foreign.rs` implements `zxdg_exporter_v2`/`zxdg_importer_v2` (and v1 through the same core) with a public `surface_for_handle`. This is the one hard blocker found; the fix is ~300 lines, the same move Skarn made for `xdg_toplevel_icon_v1`. |
| U8 | **One modal at a time, drawn above everything.** A `Ui` modal manager queues pickers and shortcut dialogs (max 8 queued). The active modal takes a Smithay `KeyboardGrab` and `PointerGrab`, clears the client keyboard focus (restored afterwards), dims every output with a scrim and draws its card on one *host* output. UI elements go into the `custom` list after the pointer and drag icon, i.e. above the overlay layer and above fullscreen windows. VT switching and the `exit` binding keep working. |
| U9 | **A tiny retained kit.** Retained model + widget state (hover/press/focus/scroll), a display list rebuilt only on change, and a `Painter` that keeps stable element ids/commit counters and texture caches. Primitives map 1:1 onto existing element types: `SolidColorRenderElement` (+`CornerClip`), `MemoryRenderBufferRenderElement` (text via `decor::text::TextRenderer`, icons via `IconLoader`, glyphs via the `decor::buttons` stroke rasteriser) and a new `Thumbnail` variant (`TextureRenderElement<VulkanTexture>`). Scroll views crop geometry and `src` (no shader change). Colours/fonts come from `[decorations]`. |
| U10 | **Live thumbnails come from the capture subsystem** (`CaptureState::thumbnail_create/view/destroy`, `01-compositor-capture.md` §12): SDR sRGB, aspect-fitted, never containing the UI overlay or the cursor, throttled to 15 fps and only updated on damage. The picker only creates thumbnails for tiles that are visible. |
| U11 | **Cursor Metadata is worth supporting** (OBS, libwebrtc prefer it; cursor motion stops producing full video frames). It needs `ext_image_copy_capture_cursor_session_v1` in Skarn (capture designer, capability bit `cursor_sessions`); the picker's "Show cursor" switch is the user's override of the app's cursor mode. |
| U12 | **Click-jacking guard.** Share/Allow/Save ignore activation for 500 ms after the dialog becomes visible (drawn disabled), so a double click in the requesting app cannot land on "Share". |

---

## 1. Integration points in today's code

| Where | What exists | What this design adds |
|-------|-------------|------------------------|
| `src/state.rs:96-101` `ClientState` | `compositor_state` only | `role: ClientRole`, `disconnect: Option<calloop::ping::Ping>`, `program: Option<String>` |
| `src/state.rs:117-137` `impl ClientData` | logs disconnects | pings `disconnect` |
| `src/state.rs:432-448` listening socket | `insert_client(stream, ClientState::default())` | unchanged (role `Regular`) |
| `src/state.rs:460` | `set_var("WAYLAND_DISPLAY")` | value also sent in the first export batch |
| `src/state.rs:463-517` globals | `create_global` for every protocol | `skarn_portal_manager_v1` (v1), xdg-foreign v1+v2 |
| `src/state.rs:277-394` `Skarn` | state fields | `portal: PortalState`, `ui: Ui`, `foreign: ForeignState`, `ui_cursor: Option<CursorIcon>` |
| `src/state.rs:608-617` `refresh_cursor_status` | decoration override | UI override first |
| `src/state.rs:673-690` `focus_window` | raise + focus | transient family raise, modal redirect |
| `src/input.rs:146-163` keyboard filter | VT + `[binds]` | modal filter; app shortcut grabs after `[binds]`; release bookkeeping |
| `src/input.rs:519-570` `update_keyboard_focus` | click focus | unchanged (it already returns while a grab is active) |
| `src/backend/render_elements.rs:205-227` | `Surface`, `Texture`, `Solid` | `Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>` |
| `src/backend/render_elements.rs:428-455` fullscreen branch | overlay layer + the window | + transient dialogs of the fullscreen window (above it, below the overlay layer) |
| `src/backend/surface.rs:528-535` `RenderContext` | space, cursor, decorations | `ui: &'a mut Ui` |
| `src/backend/surface.rs:586-618` `custom` | pointer, drag icon | `+ ui.output_elements(..)` |
| `src/backend/mod.rs:252-261` startup | XWayland, then `startup` commands | spawn portal, export fallback, gated `startup` |
| `src/backend/mod.rs:360` session pause | libinput suspend | `shortcuts.release_all()` |
| `src/config/mod.rs:139-165` `GeneralConfig` | `xwayland`, `startup`… | `portal: bool` |
| `src/config/mod.rs:383-421` `parse_keybind` | chord parser | split out `parse_chord` → `Chord` (shared with shortcut triggers) |
| `src/config/mod.rs:617-623` `child_env` | cursor env, DISPLAY | `XDG_CURRENT_DESKTOP=skarn`, `XDG_SESSION_DESKTOP=skarn` |
| `src/config/mod.rs:632-650` `apply_input_config` | recompiles binds | `shortcuts.revalidate(&self.binds)` |
| `src/decor/mod.rs:452-463,506-530` | `physical_rect`, private `SolidPart` | `SolidPart` becomes `pub(crate)` |
| `src/decor/mod.rs:661-717` | private `text()`, `font_spec()`, `icon()` | `pub(crate)` accessors for the UI |
| `src/decor/buttons.rs:54-122` | segment rasteriser for 3 buttons | generic `render_glyph(Glyph, ..)` (+ check mark, monitor, window, chevron) |
| `src/decor/icons.rs:299-500` `DesktopIndex` | `Icon=`, `StartupWMClass=` | `Name=` → `name_for(app_id)` |
| `src/shell.rs:1028-1049` `new_toplevel` | centre, bounds | dialog-client toplevels get `Transient` |
| `src/shell.rs:1326-1334` first commit | `centre_window(None)`, focus | `centre_over(parent)` for transients |
| `src/shell.rs:841-910` move/resize begin | grabs | refused while a modal UI is up |
| `src/shell.rs:1210` `toplevel_destroyed`, `src/xwayland.rs:327,629` | window teardown | `Skarn::on_window_closed(&Window)` hook |
| `src/backend/device.rs:307-380` `connector_connected` | `Output::new` with EDID make/model | `OutputIdentity { make, model, serial }` in the output's user data + `output_identity` event |
| `src/backend/scanner.rs:364-421` `EdidInfo`/`parse_edid` | make/model | serial (bytes 12–15 and descriptor `0xFF`) |
| `src/main.rs:243-327` CLI | `--test-renderer`, `--check-config` | `--ui-preview <picker|shortcuts> <out.png> [scale] [hdr]` |

---

## 2. Process model and privilege

### 2.1 Client roles

Shared with the capture design (`01` §5.1), extended by one variant:

```rust
// src/state.rs
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Who is at the other end (privileged protocols and the capture policy check this).
    pub role: ClientRole,
    /// Pinged from `ClientData::disconnected`; only set for the portal's client.
    pub disconnect: Option<calloop::ping::Ping>,
    /// `/proc/<pid>/comm` of the peer, for logs and the capture audit trail.
    pub program: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub enum ClientRole {
    #[default]
    Regular,                                   // connected to the listening socket
    Portal,                                    // xdg-desktop-portal-skarn, spawned by Skarn
    PortalDialog { dialog: DialogId },         // a socket handed in by create_dialog_client
    Sandboxed(smithay::wayland::security_context::SecurityContext), // 01 §5.2
}

pub type DialogId = u64;

/// The role of `client` (`None` for XWayland, whose client data is `XWaylandClientData`).
pub fn client_role(client: &Client) -> Option<&ClientRole> {
    client.get_data::<ClientState>().map(|state| &state.role)
}
pub fn is_portal_client(client: &Client) -> bool {
    matches!(client_role(client), Some(ClientRole::Portal))
}
```

`calloop::ping::Ping` (calloop 0.14.4, eventfd variant: `Arc<FlagOnDrop>`) is `Send + Sync`, as
`ClientData` requires. `ClientData::disconnected` (`src/state.rs:124`) calls `ping.ping()`.

Capture policy note for `01` §5.3: `PortalDialog` must classify as `Denied` for the capture globals
(the file chooser has no business capturing) but may see `ext_foreign_toplevel_list_v1` like any
regular client. Recommend: `ClientClass::Denied` for capture, list allowed.

### 2.2 The manager global

```rust
// Skarn::new, next to src/state.rs:516
dh.create_global::<Skarn, SkarnPortalManagerV1, _>(1, ());

impl GlobalDispatch<SkarnPortalManagerV1, ()> for Skarn {
    fn bind(state: &mut Skarn, _dh: &DisplayHandle, client: &Client, resource: New<SkarnPortalManagerV1>,
            _: &(), data_init: &mut DataInit<'_, Skarn>) {
        let manager = data_init.init(resource, ());
        state.portal.manager_bound(manager, client.id(), /* sends capabilities, identities, env batch */);
    }
    /// wayland-server 0.31.14 `GlobalDispatch::can_view` (src/global.rs:119): an invisible global
    /// is not announced and binding it is a protocol error.
    fn can_view(client: Client, _: &()) -> bool {
        is_portal_client(&client) || crate::portal::allow_unprivileged()   // SKARN_ALLOW_UNPRIVILEGED_PORTAL=1
    }
}
```

`allow_unprivileged()` is read once at startup; when set, Skarn logs an `error!` every time a
non-portal client binds the manager ("development switch: an unprivileged client bound the portal
protocol"). It exists so `xdg-desktop-portal-skarn --dev` (03 §3.2) can run from a terminal.

Several binds by the same portal are allowed (each gets its own capabilities/identity/env events);
`ready` is counted per bind.

### 2.3 Spawning the portal (`src/portal/supervisor.rs`)

```rust
pub struct Supervisor {
    state: ProcState,
    attempts: VecDeque<Instant>,          // exits in the last 60 s
    env: BTreeMap<String, String>,        // what is exported (resent on every bind)
    gate: StartupGate,                    // [general] startup commands waiting for `ready`
}
enum ProcState {
    Disabled,                                                         // [general] portal = false
    Running { child: std::process::Child, pidfd_token: RegistrationToken, client: ClientId,
              started: Instant, term_sent: Option<Instant> },
    Backoff { timer: RegistrationToken },
    Failed,                                                           // gave up; logged
}
```

**Binary** (`portal_binary()`): `$SKARN_PORTAL` if set; else `<dir of current_exe()>/xdg-desktop-portal-skarn`
(a `cargo build` tree puts both binaries in `target/<profile>/`); else
`$SKARN_LIBEXECDIR/xdg-desktop-portal-skarn` where `SKARN_LIBEXECDIR` is
`option_env!("SKARN_LIBEXECDIR").unwrap_or("/usr/lib")` baked at build time. `PATH` is not searched.
A missing binary is `Failed` at once (warn, env fallback, gate released).

**Spawn** (`Skarn::start_portal`, main thread only — every Skarn spawn happens there, so no other
thread can inherit the fd):

1. `let (server, child_end) = UnixStream::pair()?` (both `SOCK_CLOEXEC`).
2. `let (ping, ping_source) = calloop::ping::make_ping()?`; insert `ping_source` with callback
   `|_, _, state| state.portal_disconnected()`.
3. `let client = self.display_handle.insert_client(server, Arc::new(ClientState { role: ClientRole::Portal,
   disconnect: Some(ping), program: Some("xdg-desktop-portal-skarn".into()), ..Default::default() }))?`.
4. `rustix::io::fcntl_setfd(&child_end, FdFlags::empty())` (clear CLOEXEC on our copy just before the
   spawn, so no `pre_exec` is needed and `std` keeps using `posix_spawn`, whose exec errors are
   returned as `Err`, `src/config/mod.rs:517-519`).
5. `std::process::Command::new(bin)` with stdin/stdout `/dev/null`, stderr inherited (Skarn's
   captured stderr pipe, `src/main.rs:90-118`, so panics land in Skarn's log), `process_group(0)`,
   `env_remove("DISPLAY")`, `env("WAYLAND_SOCKET", child_end.as_raw_fd().to_string())`,
   `env("XDG_CURRENT_DESKTOP", "skarn")`, `env("XDG_SESSION_DESKTOP", "skarn")`,
   `env("XDG_SESSION_TYPE", "wayland")`, plus `self.child_env()` (cursor, DISPLAY when known).
   `WAYLAND_DISPLAY` stays set (the portal ignores it: wayland-client 0.31.15
   `Connection::connect_to_env` prefers `WAYLAND_SOCKET` and removes it, `conn.rs:47-52`).
6. `drop(child_end)`. On spawn error: kill the inserted client
   (`display_handle.backend_handle().kill_client(client.id(), DisconnectReason::ConnectionClosed)`),
   log, env fallback, `Failed`/`Backoff`.
7. `let pidfd = rustix::process::pidfd_open(Pid::from_child(&child), PidfdFlags::empty())?`; insert
   `Generic::new(pidfd, Interest::READ, Mode::Level)` whose callback calls `state.portal_exited()`
   and returns `PostAction::Remove`.

**Order at startup** (`src/backend/mod.rs:250-261`): `apply_config`, `apply_input_config`,
`start_xwayland()` (unchanged), `start_portal()`, `config::watch::install`, then
`state.portal.gate.arm(startup commands)` instead of the direct loop at `:259-261`. The gate runs the
commands on the first `ready`, after 2 s (calloop `Timer`), or immediately when the portal is
`Disabled`/`Failed`. It runs them once per compositor lifetime.

**Exit** (`portal_exited`): `child.try_wait()` reaps it (the portal is *not* in `Skarn::children`,
so `reap_children` never races it). If its client is still connected, kill it. Then:

| Exit | Action |
|------|--------|
| code 2 (no session bus), 3 (name owned by a live instance) | `Failed`, log `warn` with the reason |
| anything else while Skarn runs and `portal = true` | drop attempts older than 60 s; if 5 remain → `Failed` + `error!`; else `Backoff` with `1 s · 2^(attempts)`, capped at 30 s |
| while Skarn is shutting down | nothing |

Code 0 is restarted too: the portal only exits 0 when its Wayland connection is gone, its bus name
was lost or it was signalled, all of which are unexpected while Skarn runs (03 §3.6 lists 0 as "not
restarted"; the bounded restart here is harmless and recovers from a protocol-error kill).

**Disconnect without exit** (`portal_disconnected`, via the ping): SIGTERM through
`rustix::process::pidfd_send_signal`, arm a 2 s timer that sends SIGKILL if the pidfd has not become
readable. The exit path then restarts it. This covers a portal whose connection Skarn killed for a
protocol error but whose D-Bus side keeps the name.

**Config reload** (`apply_config`): `portal` turned off → SIGTERM, `Disabled` (no restart);
turned on → `start_portal()` with the attempt counter reset.

**Compositor exit** (after the loop, `src/backend/mod.rs:286`): SIGTERM the portal, do not wait.
Its Wayland connection closes with the display anyway.

### 2.4 Environment export

`Supervisor::set_env(name, value)` updates `env` and, if a manager is bound, sends the changed
pairs followed by `export_environment_done`. On bind the whole map is sent. Sources:

| Variable | Set when |
|----------|----------|
| `WAYLAND_DISPLAY` | `Skarn::new` (`src/state.rs:460`) |
| `XDG_CURRENT_DESKTOP=skarn`, `XDG_SESSION_DESKTOP=skarn`, `XDG_SESSION_TYPE=wayland` | constants |
| `DISPLAY=:N` | `xwayland_ready` (`src/xwayland.rs:206`), again after every XWayland restart |
| `XCURSOR_THEME`, `XCURSOR_SIZE` | `apply_cursor_config` (`src/config/mod.rs:690`) when configured |

The portal applies each batch with `org.freedesktop.DBus.UpdateActivationEnvironment(a{ss})` and
`org.freedesktop.systemd1.Manager.SetEnvironment(as)`, then (first batch only) claims its name,
restarts a stale `xdg-desktop-portal` (03 §3.4) and sends `ready`.

**Fallback** (portal `Disabled`, binary missing, or `Failed` before the first `ready`): Skarn spawns
`dbus-update-activation-environment --systemd K=V …` through `config::spawn_command` with
`Command::Argv` (reaped like every child), once at startup and again on each change. A missing tool
is a logged error, nothing more.

`child_env` (`src/config/mod.rs:617-623`) also gains `XDG_CURRENT_DESKTOP=skarn` and
`XDG_SESSION_DESKTOP=skarn`, so bind-spawned applications and D-Bus-activated ones see the same
desktop name.

### 2.5 Threat model

* **The portal is trusted.** It can capture any output or window and grab keys; consent is enforced
  by the portal showing Skarn's picker/dialog. Skarn does not second-guess its requests.
* **Nobody else can reach `skarn_portal_v1`.** Visibility is decided per client by `can_view`;
  the role is set only by Skarn when it inserts the client. XWayland (`XWaylandClientData`),
  security-context clients and dialog clients have other roles.
* **The picker cannot be spoofed or driven by clients.** It is drawn above every layer (overlay
  included) and above fullscreen windows; while it is up, all keyboard and pointer input goes to it
  through grabs; clients get `leave` events. Skarn has no virtual-keyboard/virtual-pointer/EIS
  protocols today; if any is added later it must not be able to drive the modal (open question).
* **Click-jacking:** U12.
* **Keylogging through shortcuts:** grabs need a modifier unless the key is F1–F24 or `XF86*`;
  rejected in Skarn (authoritative) and in the portal (defence in depth).
* **Untrusted strings:** app ids, names, descriptions, titles and window identifiers come from
  applications. They are length-limited by the protocol (4096 bytes, protocol error), rendered as
  text only (control characters are replaced, `decor/text.rs:225-235`), never used as paths
  (`IconLoader` refuses `/` in names, `src/decor/mod.rs:705`).

---

## 3. The protocol `skarn_portal_v1`

### 3.1 Crate `protocols/` (`skarn-protocols`)

```
protocols/
  Cargo.toml
  build.rs                    # cargo:rerun-if-changed=protocols  (wayland-scanner reads the XML inside a
                              # proc macro, which cargo does not track: without this, editing the XML
                              # does not rebuild — observed in the probe)
  protocols/skarn-portal-v1.xml
  src/lib.rs                  # the skarn_protocol! macro + `pub mod portal { pub mod v1 { … } }`
  tests/roundtrip.rs          # the probe of §3.6 as an integration test
  examples/portal-probe.rs    # a tiny portal stand-in for manual tests (feature "client")
```

```toml
[package]
name = "skarn-protocols"
version = "0.1.0"
edition = "2021"

[features]
server = ["dep:wayland-server", "wayland-protocols/server"]
client = ["dep:wayland-client", "wayland-protocols/client"]

[dependencies]
bitflags = "2"
wayland-backend = "0.3.10"
wayland-scanner = "0.31"
wayland-server = { version = "0.31.9", optional = true }     # = Smithay 0.7's requirement
wayland-client = { version = "0.31.10", optional = true }
wayland-protocols = { version = "0.32.8", features = ["staging"] }   # resolves to 0.32.13, the same crate Smithay uses
```

`src/lib.rs` re-implements the `wayland_protocol!` macro of wayland-protocols (it is crate-private
there, `wayland-protocols-0.32.13/src/protocol_macro.rs`), importing the interfaces this protocol
references:

```rust
macro_rules! skarn_protocol {
    ($path:expr, [$($imports:path),*]) => {
        #[cfg(feature = "client")] pub use self::generated::client;
        #[cfg(feature = "server")] pub use self::generated::server;
        mod generated {
            #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
            #![allow(non_upper_case_globals, non_snake_case, unused_imports, missing_docs, clippy::all)]
            #[cfg(feature = "client")]
            pub mod client {
                use wayland_client; use wayland_client::protocol::*;
                $(use $imports::{client::*};)*
                pub mod __interfaces {
                    use wayland_client::protocol::__interfaces::*;
                    $(use $imports::{client::__interfaces::*};)*
                    wayland_scanner::generate_interfaces!($path);
                }
                use self::__interfaces::*;
                wayland_scanner::generate_client_code!($path);
            }
            #[cfg(feature = "server")]
            pub mod server { /* same with wayland_server */ }
        }
    };
}
pub mod portal {
    pub mod v1 {
        skarn_protocol!("protocols/skarn-portal-v1.xml",
            [wayland_protocols::ext::image_capture_source::v1, wayland_protocols::ext::foreign_toplevel_list::v1]);
    }
}
```

The root `Cargo.toml` gains `[workspace] members = [".", "protocols", "portal", "file-chooser"]`
(profiles stay at the root, where they already are) and
`skarn-protocols = { path = "protocols", features = ["server"] }`.

### 3.2 Full XML (`protocols/protocols/skarn-portal-v1.xml`)

```xml
<?xml version="1.0" encoding="UTF-8"?>
<protocol name="skarn_portal_v1">
  <copyright>
    Copyright © 2026 the Skarn authors

    Permission is hereby granted, free of charge, to any person obtaining a
    copy of this software and associated documentation files (the "Software"),
    to deal in the Software without restriction, including without limitation
    the rights to use, copy, modify, merge, publish, distribute, sublicense,
    and/or sell copies of the Software, and to permit persons to whom the
    Software is furnished to do so, subject to the following conditions:

    The above copyright notice and this permission notice (including the next
    paragraph) shall be included in all copies or substantial portions of the
    Software.

    THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
    IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
    FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL
    THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
    LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
    FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
    DEALINGS IN THE SOFTWARE.
  </copyright>

  <description summary="private link between Skarn and xdg-desktop-portal-skarn">
    This protocol is private to Skarn. Its only global, skarn_portal_manager_v1,
    is advertised to and bindable by exactly one kind of client: the process
    Skarn spawned itself as its portal backend (xdg-desktop-portal-skarn), which
    reaches the compositor over a socket Skarn created and handed down in
    WAYLAND_SOCKET. Every other client, XWayland and the portal's own dialog
    clients included, never sees the global; binding it anyway is the usual
    wl_registry error.

    The protocol carries what the standard protocols cannot express:

    - the consent UI that Skarn draws itself: the screencast source picker and
      the global shortcuts dialog;
    - the "whole workspace" (all outputs) image capture source, handed out as an
      ordinary ext_image_capture_source_v1;
    - global shortcut grabs, with activation and deactivation events;
    - dialog clients: portal dialog processes (the file chooser) connected
      through a socket the portal hands in, parented to the window of the
      application that asked for them;
    - output identities (EDID make, model and serial) for restoring screencast
      selections across sessions;
    - the session environment Skarn wants exported to D-Bus activation and to
      the systemd user manager, and the portal's readiness.

    Window identifiers ("parent_window" arguments) use the xdg-desktop-portal
    syntax: "wayland:HANDLE" where HANDLE was produced by zxdg_exporter_v2 or
    zxdg_exporter_v1, "x11:XID" with XID in hexadecimal (an optional "0x" prefix
    is accepted), or the empty string. An identifier Skarn cannot resolve is not
    an error: the request behaves as if no parent was given.

    Shortcut triggers use Skarn's key binding chord syntax, which also accepts
    the XDG shortcuts specification spelling: modifiers joined with "+" to one
    xkb keysym name. Modifier names are case-insensitive: Super, Logo, Mod4 or
    Win; Ctrl or Control; Alt, Mod1 or Meta; Shift. "LOGO+SHIFT+p" and
    "Super+Shift+P" are the same trigger. Triggers naming NUM (Num Lock), with
    no key, or with an unknown keysym are invalid. Skarn always reports
    triggers in its canonical form: the modifiers in the order Super, Ctrl,
    Alt, Shift, then the xkb name of the lower-case keysym ("Super+Shift+p",
    "Ctrl+Alt+Return"), and describes them for people with single letters in
    upper case ("Super+Shift+P").

    Every string argument must be valid UTF-8 of at most 4096 bytes. A longer
    string is the invalid_string protocol error of the interface the request
    belongs to.
  </description>

  <interface name="skarn_portal_manager_v1" version="1">
    <description summary="entry point of the Skarn portal">
      Right after the bind Skarn sends, in this order: capabilities, one
      output_identity per output, and one batch of export_environment events
      terminated by export_environment_done. The portal applies the batch, takes
      its D-Bus name and then sends ready.
    </description>

    <enum name="error">
      <entry name="already_ready" value="0" summary="ready was sent twice"/>
      <entry name="invalid_socket" value="1"
             summary="the fd given to create_dialog_client is not a connected unix stream socket"/>
      <entry name="invalid_string" value="2" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="capability" bitfield="true">
      <entry name="picker" value="1" summary="create_screencast_picker shows a picker"/>
      <entry name="workspace_source" value="2" summary="create_workspace_source gives a working source"/>
      <entry name="shortcuts" value="4" summary="register_shortcut and create_shortcuts_dialog work"/>
      <entry name="dialog_clients" value="8" summary="create_dialog_client parents dialogs"/>
      <entry name="cursor_sessions" value="16"
             summary="ext_image_copy_capture_manager_v1.create_pointer_cursor_session is implemented"/>
    </enum>

    <enum name="dialog_flags" bitfield="true">
      <entry name="modal" value="1"
             summary="the parent cannot take the keyboard focus while a toplevel of the dialog client is mapped"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="destroy the manager">
        Objects created through the manager are not affected.
      </description>
    </request>

    <event name="capabilities">
      <description summary="what this Skarn implements">
        Sent once, first. A request whose capability bit is missing is not a
        protocol error: pickers and shortcut dialogs are cancelled with reason
        unavailable, shortcuts are rejected with reason unavailable, workspace
        sources are inert (their capture sessions stop at once) and dialog
        clients are accepted without a parent.
      </description>
      <arg name="flags" type="uint" enum="capability"/>
    </event>

    <event name="output_identity">
      <description summary="the physical identity of an output">
        Sent for every output after capabilities, then for each output that
        appears later, before or after its wl_output global (the portal pairs
        them by name). name is the wl_output name ("DP-1"); make and model come
        from the EDID (make is the vendor name for well-known PNP ids, else the
        id; model is the monitor name, else the product code in hexadecimal);
        serial is the EDID serial string, else the serial number in decimal,
        else empty. An output without an EDID has empty make, model and serial.
      </description>
      <arg name="name" type="string"/>
      <arg name="make" type="string"/>
      <arg name="model" type="string"/>
      <arg name="serial" type="string"/>
    </event>

    <event name="export_environment">
      <description summary="a variable to export to the session">
        One variable the portal must publish to the D-Bus activation
        environment (org.freedesktop.DBus.UpdateActivationEnvironment) and, when
        a systemd user manager is running, to its environment
        (org.freedesktop.systemd1.Manager.SetEnvironment), so that services
        started later (the xdg-desktop-portal frontend first of all) find the
        compositor. Variables arrive in batches terminated by
        export_environment_done; the portal applies a batch as a whole.

        The first batch carries at least WAYLAND_DISPLAY,
        XDG_CURRENT_DESKTOP=skarn, XDG_SESSION_DESKTOP=skarn and
        XDG_SESSION_TYPE=wayland. Later batches carry changes: DISPLAY once
        XWayland is ready (again after it restarted), XCURSOR_THEME and
        XCURSOR_SIZE when the configuration changes them.
      </description>
      <arg name="name" type="string"/>
      <arg name="value" type="string"/>
    </event>

    <event name="export_environment_done">
      <description summary="end of an export batch"/>
    </event>

    <request name="ready">
      <description summary="the portal is serving">
        The first export batch was applied and the portal owns
        org.freedesktop.impl.portal.desktop.skarn on the session bus. Skarn
        runs its startup commands after this request, or after a timeout when
        it never comes. Sending ready twice is the already_ready error.
      </description>
    </request>

    <request name="create_screencast_picker">
      <description summary="prepare a screencast source picker">
        Creates a picker description. Nothing is shown until
        skarn_screencast_picker_v1.show.
      </description>
      <arg name="id" type="new_id" interface="skarn_screencast_picker_v1"/>
    </request>

    <request name="create_workspace_source">
      <description summary="a capture source covering every output">
        Creates an ext_image_capture_source_v1 whose images show all outputs
        composed in the compositor's global layout: the bounding box of the
        output rectangles, gaps black, at the largest output scale, at most
        8192 pixels per side. It is used with ext_image_copy_capture_manager_v1
        like any other source. Its buffer constraints change when outputs are
        added, removed, moved, rescaled or change mode.
      </description>
      <arg name="source" type="new_id" interface="ext_image_capture_source_v1"/>
    </request>

    <request name="register_shortcut">
      <description summary="grab a global shortcut for an application">
        Asks Skarn to deliver trigger to the application app_id as the
        shortcut shortcut_id. Skarn answers with registered or rejected. The
        grab lasts until the object is destroyed or rejected. The portal only
        registers triggers the user assigned in a shortcuts dialog (now or in
        an earlier session of the same application).
      </description>
      <arg name="id" type="new_id" interface="skarn_shortcut_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="shortcut_id" type="string"/>
      <arg name="trigger" type="string"/>
    </request>

    <request name="create_shortcuts_dialog">
      <description summary="prepare the global shortcuts dialog">
        Creates the description of one consent/assignment dialog for the
        application app_id (app_name is the human readable name the portal
        resolved, or empty). Nothing is shown until
        skarn_shortcuts_dialog_v1.show. parent_window chooses the output the
        dialog appears on.
      </description>
      <arg name="id" type="new_id" interface="skarn_shortcuts_dialog_v1"/>
      <arg name="app_id" type="string"/>
      <arg name="app_name" type="string"/>
      <arg name="parent_window" type="string"/>
      <arg name="mode" type="uint" enum="skarn_shortcuts_dialog_v1.mode"/>
    </request>

    <request name="create_dialog_client">
      <description summary="connect a portal dialog process">
        The portal creates a connected unix stream socket pair, passes one end
        here and the other to a dialog process it spawns (the file chooser) as
        WAYLAND_SOCKET. Skarn accepts the socket as a new, unprivileged client,
        exactly as if it had connected to the display socket, and treats every
        toplevel of that client as a transient child of parent_window: placed
        centred over it, kept above it (also above it when it is fullscreen)
        and, with the modal flag, taking the keyboard focus whenever the parent
        would get it. The client cannot bind skarn_portal_manager_v1.

        Skarn answers with exactly one skarn_portal_dialog_v1.parent event. An
        fd that is not a connected unix stream socket is the invalid_socket
        error.
      </description>
      <arg name="id" type="new_id" interface="skarn_portal_dialog_v1"/>
      <arg name="socket" type="fd"/>
      <arg name="parent_window" type="string"/>
      <arg name="flags" type="uint" enum="dialog_flags"/>
    </request>
  </interface>

  <interface name="skarn_screencast_picker_v1" version="1">
    <description summary="a screencast source picker drawn by Skarn">
      Describes one choice of screencast sources the user has to make. The
      portal configures it with the set_* and preselect_* requests and sends
      show. Skarn then shows its picker as a modal overlay (queued behind any
      other Skarn dialog that is already up) and answers exactly once: with
      one or more selected_* events followed by done, or with cancelled.

      After done or cancelled the object is inert and the portal destroys it.
      Destroying it earlier closes the picker, or drops it from the queue,
      without an answer (the application closed the request, or the portal is
      shutting down).

      Defaults when a request is not sent: no application, no parent, source
      types monitor, a single selection, cursor hidden, persist mode none,
      nothing preselected.
    </description>

    <enum name="error">
      <entry name="already_shown" value="0"
             summary="a set_*, preselect_* or show request after show"/>
      <entry name="invalid_source_types" value="1"
             summary="set_source_types without any known type"/>
      <entry name="invalid_string" value="2" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="source_type" bitfield="true">
      <entry name="monitor" value="1" summary="one output"/>
      <entry name="window" value="2" summary="one toplevel window"/>
      <entry name="workspace" value="4" summary="all outputs as laid out"/>
    </enum>

    <enum name="persist_mode">
      <entry name="none" value="0" summary="the application did not ask to remember the choice"/>
      <entry name="transient" value="1" summary="remembered while the application runs"/>
      <entry name="persistent" value="2" summary="remembered until the user revokes it"/>
    </enum>

    <enum name="cancel_reason">
      <entry name="dismissed" value="0" summary="the user cancelled the picker"/>
      <entry name="parent_closed" value="1" summary="the parent window went away while the picker was up"/>
      <entry name="unavailable" value="2"
             summary="Skarn cannot show a picker (no output, no picker support, or too many dialogs queued)"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="close the picker without an answer"/>
    </request>

    <request name="set_app">
      <description summary="who is asking">
        Named in the picker's heading ("APP wants to share your screen") with
        the application's icon, both looked up from app_id when app_name is
        empty. When app_id is empty too, the parent window's application is
        used, else the heading names no application.
      </description>
      <arg name="app_id" type="string"/>
      <arg name="app_name" type="string"/>
    </request>

    <request name="set_parent_window">
      <description summary="the requesting window">
        The picker appears on the output showing most of this window. When the
        window is closed while the picker is up or queued, the picker is
        cancelled with parent_closed.
      </description>
      <arg name="parent_window" type="string"/>
    </request>

    <request name="set_source_types">
      <description summary="what may be shared">
        Unknown bits are ignored; a value without any known bit is the
        invalid_source_types error. The workspace entry is only offered when
        at least two outputs exist.
      </description>
      <arg name="types" type="uint" enum="source_type"/>
    </request>

    <request name="set_multiple">
      <description summary="allow several sources">
        Nonzero lets the user select more than one source.
      </description>
      <arg name="multiple" type="uint"/>
    </request>

    <request name="set_cursor_visible">
      <description summary="initial state of the Show cursor switch">
        Nonzero turns the switch on initially (the application asked for a
        cursor mode that shows the cursor). The user can change it; done
        reports the final state.
      </description>
      <arg name="visible" type="uint"/>
    </request>

    <request name="set_persist">
      <description summary="remembering the choice">
        With a mode other than none the picker shows a remember switch,
        initially in the state remember (nonzero: on), labelled "Remember while
        the app runs" for transient and "Remember this selection" for
        persistent; done reports its final state. With mode none no switch is
        shown and done reports remember 0.
      </description>
      <arg name="mode" type="uint" enum="persist_mode"/>
      <arg name="remember" type="uint"/>
    </request>

    <request name="preselect_output">
      <description summary="preselect an output">
        Selects the output with this wl_output name when the picker opens (a
        restore that failed only in part). Unknown names are ignored.
      </description>
      <arg name="name" type="string"/>
    </request>

    <request name="preselect_toplevel">
      <description summary="preselect a window">
        Selects the toplevel with this ext_foreign_toplevel_handle_v1
        identifier when the picker opens. Unknown identifiers are ignored.
      </description>
      <arg name="identifier" type="string"/>
    </request>

    <request name="preselect_workspace">
      <description summary="preselect all outputs"/>
    </request>

    <request name="show">
      <description summary="show the picker">
        Ends the configuration. The picker is shown now or, if another Skarn
        dialog is up, when that one closes.
      </description>
    </request>

    <event name="selected_output">
      <description summary="the user chose an output">
        name is the output's wl_output name (the connector name, "DP-1"). The
        portal turns it into a source with
        ext_output_image_capture_source_manager_v1.create_source.
      </description>
      <arg name="name" type="string"/>
    </event>

    <event name="selected_toplevel">
      <description summary="the user chose a window">
        identifier is the ext_foreign_toplevel_handle_v1 identifier of the
        window; the portal turns it into a source with
        ext_foreign_toplevel_image_capture_source_manager_v1.create_source.
        width and height are the window's size in logical pixels when it was
        chosen (for the stream's size property).
      </description>
      <arg name="identifier" type="string"/>
      <arg name="width" type="int"/>
      <arg name="height" type="int"/>
    </event>

    <event name="selected_workspace">
      <description summary="the user chose all outputs">
        The portal creates the source with
        skarn_portal_manager_v1.create_workspace_source.
      </description>
    </event>

    <event name="done">
      <description summary="the user confirmed">
        Ends the answer. The selected_* events before it come in the order the
        user selected the sources; there is at least one. cursor_visible and
        remember are the final states of the two switches (0 or 1).
      </description>
      <arg name="cursor_visible" type="uint"/>
      <arg name="remember" type="uint"/>
    </event>

    <event name="cancelled">
      <description summary="no sources were chosen"/>
      <arg name="reason" type="uint" enum="cancel_reason"/>
    </event>
  </interface>

  <interface name="skarn_shortcut_v1" version="1">
    <description summary="one global shortcut grab">
      Created by skarn_portal_manager_v1.register_shortcut. Skarn first sends
      registered or rejected. After registered, pressing the trigger anywhere
      sends activated and releasing its key sends deactivated; the key events
      never reach the focused client. Skarn's own key bindings and virtual
      terminal switching always take precedence.

      A registered grab can later be rejected (for example when a
      configuration reload gives its trigger to one of Skarn's own bindings).
      A rejected grab is inert; the portal destroys it.
    </description>

    <enum name="reject_reason">
      <entry name="invalid" value="0" summary="the trigger cannot be parsed, names NUM or has no key"/>
      <entry name="unsafe" value="1"
             summary="the trigger has no modifier and its key is not F1-F24 or an XF86 key"/>
      <entry name="reserved" value="2"
             summary="one of Skarn's key bindings or a virtual terminal switch uses the trigger"/>
      <entry name="taken" value="3" summary="another shortcut uses the trigger"/>
      <entry name="unavailable" value="4" summary="Skarn does not implement shortcut grabs"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="release the grab">
        A trigger held down at this moment gets no deactivated event; its key
        release is still swallowed.
      </description>
    </request>

    <event name="registered">
      <description summary="the grab is active">
        trigger is the canonical form of the requested trigger;
        trigger_description is how to press it, for people.
      </description>
      <arg name="trigger" type="string"/>
      <arg name="trigger_description" type="string"/>
    </event>

    <event name="rejected">
      <description summary="the grab is not, or no longer, active"/>
      <arg name="reason" type="uint" enum="reject_reason"/>
    </event>

    <event name="activated">
      <description summary="the trigger was pressed">
        The time is CLOCK_MONOTONIC, as in wp_presentation.
        activation_token is an xdg_activation_v1 token the application may use
        to raise its window, or null when Skarn has none to give.
      </description>
      <arg name="tv_sec_hi" type="uint"/>
      <arg name="tv_sec_lo" type="uint"/>
      <arg name="tv_nsec" type="uint"/>
      <arg name="activation_token" type="string" allow-null="true"/>
    </event>

    <event name="deactivated">
      <description summary="the trigger was released">
        Sent when the trigger's key is released, and also when Skarn stops
        delivering keys while it is held (the session switched away from the
        virtual terminal, or a Skarn dialog took the keyboard).
      </description>
      <arg name="tv_sec_hi" type="uint"/>
      <arg name="tv_sec_lo" type="uint"/>
      <arg name="tv_nsec" type="uint"/>
    </event>
  </interface>

  <interface name="skarn_shortcuts_dialog_v1" version="1">
    <description summary="the global shortcuts dialog drawn by Skarn">
      Describes one consent/assignment dialog. The portal adds the rows with
      add_shortcut and sends show. Skarn shows the dialog as a modal overlay
      (queued behind any other Skarn dialog) and answers exactly once: with an
      assigned event for every row followed by done when the user confirmed,
      or with cancelled.

      The dialog does not register anything: after done the portal stores the
      assignment and registers the grabs. While the dialog is up, a trigger
      used by one of Skarn's bindings, by a virtual terminal switch or by a
      registered grab of another application is shown as a conflict and
      cannot be confirmed; grabs of the application the dialog is for are
      not conflicts, because the result replaces them.

      After done or cancelled the object is inert and the portal destroys it.
      Destroying it earlier closes the dialog without an answer.
    </description>

    <enum name="error">
      <entry name="already_shown" value="0" summary="add_shortcut or show after show"/>
      <entry name="duplicate_id" value="1" summary="two rows with the same shortcut id"/>
      <entry name="too_many" value="2" summary="more than 128 rows"/>
      <entry name="invalid_string" value="3" summary="a string argument is too long or not UTF-8"/>
    </enum>

    <enum name="mode">
      <entry name="bind" value="0"
             summary="an application asks for shortcuts: consent (Allow) and assignment"/>
      <entry name="configure" value="1" summary="the user edits the shortcuts of an application (Save)"/>
    </enum>

    <enum name="row_flags" bitfield="true">
      <entry name="new" value="1" summary="the application asks for this shortcut for the first time"/>
    </enum>

    <enum name="cancel_reason">
      <entry name="dismissed" value="0" summary="the user cancelled the dialog"/>
      <entry name="unavailable" value="1"
             summary="Skarn cannot show the dialog (no output, no dialog support, or too many dialogs queued)"/>
    </enum>

    <request name="destroy" type="destructor">
      <description summary="close the dialog without an answer"/>
    </request>

    <request name="add_shortcut">
      <description summary="add one row">
        description says what the shortcut does. preferred_trigger is what the
        application suggests and current_trigger what the user assigned before
        (null or empty: none). The row starts with current_trigger when there
        is one, else with preferred_trigger when it is valid and free, else
        unassigned. Rows appear in the order they are added.
      </description>
      <arg name="shortcut_id" type="string"/>
      <arg name="description" type="string"/>
      <arg name="preferred_trigger" type="string" allow-null="true"/>
      <arg name="current_trigger" type="string" allow-null="true"/>
      <arg name="flags" type="uint" enum="row_flags"/>
    </request>

    <request name="show">
      <description summary="show the dialog"/>
    </request>

    <event name="assigned">
      <description summary="the confirmed trigger of one row">
        trigger is canonical, or empty when the user left the row unassigned;
        trigger_description is empty when trigger is.
      </description>
      <arg name="shortcut_id" type="string"/>
      <arg name="trigger" type="string"/>
      <arg name="trigger_description" type="string"/>
    </event>

    <event name="done">
      <description summary="the user confirmed; ends the assigned events"/>
    </event>

    <event name="cancelled">
      <description summary="the user closed the dialog without confirming"/>
      <arg name="reason" type="uint" enum="cancel_reason"/>
    </event>
  </interface>

  <interface name="skarn_portal_dialog_v1" version="1">
    <description summary="a portal dialog client">
      Created by skarn_portal_manager_v1.create_dialog_client. Every toplevel
      the client maps is a transient child of the resolved parent window. The
      client is otherwise an ordinary unprivileged client.

      Destroying this object ends the parent relationship (the client's
      windows become ordinary windows) but does not disconnect the client,
      which goes away when its process exits.
    </description>

    <request name="destroy" type="destructor">
      <description summary="forget the parent relationship"/>
    </request>

    <event name="parent">
      <description summary="the parent Skarn resolved">
        Sent exactly once, right after creation. found is 1 when
        parent_window named a live window, else 0. app_id is that window's
        application id (for an X11 window its WM_CLASS class, else its
        instance), empty when unknown.
      </description>
      <arg name="found" type="uint"/>
      <arg name="app_id" type="string"/>
    </event>

    <event name="parent_closed">
      <description summary="the parent window went away">
        The parent window was closed or unmapped. The dialog client's windows
        are now ordinary windows; the portal should end the request.
      </description>
    </event>
  </interface>
</protocol>
```

### 3.3 Server implementation (`src/portal/protocol.rs`)

Handlers are implemented directly on `Skarn`, like every other handler in `src/state.rs`. Object
user data is `()` except `skarn_portal_dialog_v1` (`DialogId`); per-object state lives in
`PortalState` maps keyed by `ObjectId`, owned by the main thread:

```rust
pub struct PortalState {
    pub supervisor: Supervisor,                               // §2.3
    managers: HashMap<ObjectId, ManagerEntry>,                // { resource, client, ready: bool }
    pickers: HashMap<ObjectId, PickerRequest>,                // configuring / queued / visible
    shortcut_dialogs: HashMap<ObjectId, ShortcutsDialogRequest>,
    pub grabs: ShortcutGrabs,                                 // §5
    dialogs: HashMap<DialogId, DialogLink>,                   // §4.3
    next_dialog: DialogId,
}
pub struct PickerRequest {
    pub resource: SkarnScreencastPickerV1,
    pub app_id: String, pub app_name: String,
    pub parent_window: String,
    pub types: SourceTypes,            // bitflags: MONITOR | WINDOW | WORKSPACE
    pub multiple: bool,
    pub cursor_visible: bool,
    pub persist: PersistMode, pub remember: bool,
    pub preselect: Vec<SourceKey>,     // Output(name) | Toplevel(identifier) | Workspace
    pub phase: Phase,                  // Configuring | Shown (queued or visible) | Answered
}
```

Every string argument goes through `check_str(resource, &s, code)` (UTF-8 is guaranteed by the
scanner; the length check posts `invalid_string`). Requests after `show` post `already_shown`.
`Dispatch::destroyed` removes the entry and, if it is in the UI queue or visible, calls
`ui.remove_owner(ModalOwner::…(id))` (no event). A dialog/picker whose client is the portal dies with
it: wayland-server calls `destroyed` for every object of a disconnected client.

Answering is the portal module's job, not the UI's: the UI returns a pure `PickerOutcome` /
`ShortcutsOutcome` (§6.2) and `portal::protocol::answer_picker(owner, outcome)` translates:

| `PickerOutcome` | Events |
|-----------------|--------|
| `Share { sources, cursor_visible, remember }` | `selected_output(name)` / `selected_toplevel(id, w, h)` / `selected_workspace` in selection order, then `done(cursor_visible, remember)` (`remember` forced 0 when persist is `none`) |
| `Cancel(reason)` | `cancelled(reason)` |

### 3.4 Message sequences

**Screencast (Start with the picker).**

```
portal                                        Skarn
create_screencast_picker(p) ───────────────►  PickerRequest{Configuring}
p.set_app("org.mozilla.firefox", "")          (name/icon resolved from the .desktop file)
p.set_parent_window("wayland:Rj9s…")
p.set_source_types(monitor|window|workspace)
p.set_multiple(0)  p.set_cursor_visible(1)
p.set_persist(persistent, 1)
p.show() ─────────────────────────────────►  resolve parent → host output; Ui::open (or queue)
                                             … user selects DP-1, turns Remember off, Share …
          ◄──────────────── p.selected_output("DP-1")
          ◄──────────────── p.done(1, 0)
p.destroy()
ext_output_image_capture_source_manager_v1.create_source(wl_output "DP-1") …   (standard capture)
```

**Workspace:** `selected_workspace` → the portal sends
`manager.create_workspace_source(new source)`; Skarn calls
`capture::init_source(data_init, source, CaptureSource::Workspace)` (`01` §7.3).

**Global shortcuts (BindShortcuts with a new id).**

```
create_shortcuts_dialog(d, "com.obsproject.Studio", "OBS Studio", parent, bind) ─►
d.add_shortcut("toggle-recording", "Toggle recording", "CTRL+ALT+r", null, new)
d.add_shortcut("push-to-talk", "Push to talk", null, "", 0)
d.show() ─►                                   modal dialog …  user assigns, Allow
  ◄── d.assigned("toggle-recording", "Ctrl+Alt+r", "Ctrl+Alt+R")
  ◄── d.assigned("push-to-talk", "", "")
  ◄── d.done
register_shortcut(g, "com.obsproject.Studio", "toggle-recording", "Ctrl+Alt+r") ─►
  ◄── g.registered("Ctrl+Alt+r", "Ctrl+Alt+R")
… user presses Ctrl+Alt+R …  ◄── g.activated(t, null)   … releases R … ◄── g.deactivated(t)
```

**File chooser.**

```
(a, b) = socketpair()
create_dialog_client(d, a, "x11:4600003", modal) ─► insert client(a) as PortalDialog{d}; resolve XID
  ◄── d.parent(1, "steam")
spawn skarn-file-chooser with fd 3 = b, WAYLAND_SOCKET=3, WAYLAND_DISPLAY removed
chooser maps its toplevel ─► Transient{parent: Steam window, modal}: centred over it, raised, focused
… parent closes ─►  ◄── d.parent_closed   (portal answers the request with 2 and SIGTERMs the chooser)
chooser exits ─► d.destroy()
```

### 3.5 Versioning and errors

All interfaces are version 1. Additive changes (new setters on the picker, new capability bits,
new row flags) bump the interface version; the portal binds `min(advertised, known)`. Errors are
posted only for malformed requests (length, duplicates, order); anything that depends on the
compositor's state (unknown output name, dead parent, no picker yet, queue full) is answered with
an event, never an error, because the portal cannot know it in advance.

Limits: 4096 bytes per string; 8 queued modals (the 9th is answered `unavailable`); 128 rows per
shortcuts dialog; 1024 live shortcut grabs per client (`register_shortcut` beyond that is answered
`rejected(unavailable)`); 16 preselect entries per picker (extra ones ignored).

### 3.6 Verification

A scratch workspace (`scratchpad/design/scratch-ui/`) holds the `skarn-protocols` crate exactly as
specified and a probe binary that runs a wayland-server `Display` and two wayland-client
connections over `UnixStream::pair()` in one process:

* the unprivileged client's registry is empty, the privileged one sees
  `skarn_portal_manager_v1` (`can_view` reading `Client::get_data::<ClientState>()`);
* `create_workspace_source` initialises a `New<ExtImageCaptureSourceV1>` from the manager's
  dispatcher;
* `create_dialog_client` delivers an `OwnedFd` that becomes a `UnixStream`;
* the cross-interface enum `skarn_shortcuts_dialog_v1.mode` in a manager request, the bitfield
  `WEnum`s and the nullable strings round-trip.

Run: `CARGO_TARGET_DIR=$PWD/target cargo build --offline && ./target/debug/probe`. It revealed the
`build.rs` requirement of §3.1.

### 3.7 Reconciliation with the other designs

| Proposal (source) | Decision |
|-------------------|----------|
| Picker results as `wl_output` / `ext_foreign_toplevel_handle_v1` objects (03 §11.1) | **Changed:** strings (names / identifiers). No race with outputs the portal has not bound yet, no server-side lookups of per-client resources, and the portal's restore matcher already works on names and identifiers. 01 §7.4 recommends the same. |
| `selected_toplevel` carries the logical size (03 §7.5) | **Adopted** (`width`, `height`). |
| `get_output_identity(wl_output)` object (03 §11.1) | **Changed** to a pushed `output_identity(name, make, model, serial)` event on the manager (fewer objects; paired by name). The EDID serial is added to `parse_edid` in WP-U3. |
| `capabilities` event (03 §11.1) | **Adopted**, plus `cursor_sessions` bit (set by the capture subsystem). |
| Per-(app, id) grabs + separate shortcuts dialog (03 §11.1) | **Adopted** (it replaced my session-object design): mechanism in Skarn, persistence and fan-out in the portal. Triggers in Skarn chord syntax, XDG spelling accepted. |
| `dialog_parent(pid, …)` (03 §10.1) vs `create_dialog_client(fd, …)` (04 §5.2) | **`create_dialog_client`** (04's shape, which matches mine): no pid matching, no map-before-request race, the client's role is known when it connects. **The portal must adopt it** (socketpair + fd 3 + `WAYLAND_SOCKET=3`, as 04 §4.1 describes). |
| `skarn_portal_dialog_v1.parent(found, app_id)` (04 §5.2) | **Adopted**, plus `parent_closed`. |
| Environment exported by the portal from its own environment (03 §3.4) | **Adopted with events**: Skarn tells the portal what to export (so DISPLAY, which exists only after XWayland is ready, is exported too). The portal still does the D-Bus/systemd calls and the stale-frontend restart. |
| Restart: exit 0/3 not restarted, ≤5 per 60 s (03 §3.1) | **Adopted**, except exit 0 is restarted (bounded; it only happens after a disconnect Skarn did not intend). Exit 2 is not restarted either. |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` (03 §11.2) | **Adopted**, loud. |
| Fullscreen parent must show its dialog (04 §5.3) | **Adopted** (§4.4). |

---

## 4. Window identifiers and dialog parenting

### 4.1 Resolving `parent_window`

```rust
// src/portal/dialog.rs
impl Skarn {
    /// "wayland:HANDLE" | "x11:XID" | "" → the window, if it is alive and mapped (or minimized).
    pub fn resolve_parent_window(&self, id: &str) -> Option<Window> {
        if let Some(handle) = id.strip_prefix("wayland:") {
            let surface = self.foreign.surface_for_handle(handle)?;       // §4.2
            return self.window_for_surface_tree(&surface);                // src/state.rs:584
        }
        if let Some(xid) = id.strip_prefix("x11:") {
            let xid = u32::from_str_radix(xid.trim_start_matches("0x"), 16).ok()?;
            return self.space.elements().chain(self.minimized.iter().map(|m| &m.window))
                .find(|w| crate::window::x11_window_id(w) == Some(xid)).cloned();
        }
        None
    }
}
// src/window.rs (the one module that matches xdg vs X11)
pub fn x11_window_id(window: &Window) -> Option<u32>   // X11Surface::window_id(), smithay-0.7.0 xwm/surface.rs:207
```

X11 parents are matched against managed windows only. A GTK/Qt X11 app passes its toplevel's XID;
a transient X11 window whose XID is passed resolves too (it is a managed window).

### 4.2 In-tree xdg-foreign (`src/foreign.rs`)

Why in tree: Smithay's `XdgForeignState { exported: HashMap<XdgForeignHandle, ExportedState>, .. }`
and `XdgForeignHandle` are private (`smithay-0.7.0/src/wayland/xdg_foreign/mod.rs:55,95-99`); there is
no lookup from a handle to a surface, which is exactly what the portal needs. Toolkits on this
machine: GTK 3.24.32 (`libgdk-3.so`) and GTK 4 bind both `zxdg_exporter_v1` and `_v2`; Qt 6
(`libxdg-shell.so` shell integration) binds `_v2` only. v2 is required, v1 is the same code.

```rust
pub struct ForeignState {
    exported: HashMap<String, Exported>,            // handle → exported surface
    v2: (GlobalId, GlobalId), v1: (GlobalId, GlobalId),
}
struct Exported {
    surface: WlSurface,
    exporter_object: ExportedObject,                // ZxdgExportedV2 | ZxdgExportedV1
    imports: Vec<ImportedObject>,                   // ZxdgImportedV2 | ZxdgImportedV1
    children: Vec<(WlSurface, ImportedObject)>,     // set_parent_of relationships it created
}
impl ForeignState {
    pub fn new(dh: &DisplayHandle) -> Self;         // four globals, version 1 each
    pub fn surface_for_handle(&self, handle: &str) -> Option<WlSurface>;
}
```

* **Handles:** 32 characters of `[A-Za-z0-9]` from `rustix::rand::getrandom` (Skarn's rustix gains the
  `rand` feature). ~190 bits, unguessable, so a handle is a capability as the protocol intends.
* **`zxdg_exporter_v2.export_toplevel(id, surface)`:** the surface must have the `xdg_toplevel`
  role, else `zxdg_exporter_v2::Error::InvalidSurface`. Send `handle`. v1 `export` accepts any
  surface with a role (GTK 3 exports its toplevel's surface).
* **`zxdg_imported_v2.set_parent_of(surface)`:** the child must be an `xdg_toplevel` (else
  `InvalidSurface`); set `XdgToplevelSurfaceData::parent = Some(exported_surface)` (the field is
  `pub`, `smithay-0.7.0/src/wayland/shell/xdg/mod.rs:350`), remember the relationship, and call
  `Skarn::transient_changed(child)` (§4.4). Unknown handle → the imported object gets `destroyed`
  right away, as the spec requires.
* **Teardown:** exported object or exported surface destroyed → every import of the handle gets
  `destroyed`, parents set through it are cleared (`transient_changed` again). Imported object
  destroyed → the relationships it created are cleared.
* `xdg-desktop-portal-gtk` (the fallback backend for Screenshot etc.) parents its GTK dialogs with
  the importer, so the importer is useful beyond Skarn's portal.

### 4.3 Dialog clients (`create_dialog_client`)

```rust
pub struct DialogLink {
    pub resource: SkarnPortalDialogV1,
    pub client: ClientId,
    pub parent: Option<Window>,
    pub modal: bool,
}
```

1. Validate the fd: `rustix::net::sockopt::socket_type(&fd) == SocketType::STREAM` and
   `rustix::net::sockopt::socket_domain(&fd) == AddressFamily::UNIX` (both in rustix 1.1.5
   `net/sockopt.rs:317,588`), else post `invalid_socket`.
2. `id = next_dialog++`; `display_handle.insert_client(UnixStream::from(fd), Arc::new(ClientState { role:
   ClientRole::PortalDialog { dialog: id }, ..Default::default() }))`. Failure: `parent(0, "")` and log.
3. `parent = resolve_parent_window(parent_window)`; send `parent(found, app_id)` with
   `window::app_id(&parent)` (`src/window.rs:121`, the WM_CLASS class for X11).
4. Store the link. The link is removed on `destroy`; a link whose client has gone stays harmlessly
   until then.

In `new_toplevel` (`src/shell.rs:1028`): if the toplevel's client role is `PortalDialog { dialog }`
and the link has a live parent, store `Transient { parent, modal, kind: TransientKind::PortalDialog(dialog) }`
in the window's user data (new `RefCell<Option<Transient>>`, next to `WindowState`,
`src/shell.rs:90`). A dialog client's second toplevel is treated the same way.

### 4.4 Transient-window policy (`src/shell.rs`, `src/state.rs`)

`crate::window::transient_parent(&Window) -> Option<(Window, bool /*modal*/)>` returns, in order:
the `Transient` user data (portal dialogs), else the toplevel's `parent()` (same-client
`xdg_toplevel.set_parent` or an xdg-foreign import) mapped to its window, non-modal. X11
`WM_TRANSIENT_FOR` is out of scope for this milestone.

* **Placement.** At the first commit (`src/shell.rs:1326-1330`), a window with a mapped transient
  parent is placed by `centre_over(frame_size, parent_frame, work_area)` instead of
  `centre_window(None)`: the dialog frame's centre goes to the parent frame's centre
  (`window_frame(parent)`, `src/decor/mod.rs:994`), then it is clamped into the work area of the
  parent's output (`Skarn::work_area`, `src/layer.rs:68`); a dialog larger than the work area is
  pinned to its top-left. (Pure function; unit-tested.)
* **Stacking.** `focus_window` (`src/state.rs:673`) raises the whole family: the root parent, then
  its transient children in their current stacking order, so a dialog never ends up under its
  parent. `Space::raise_element(window, activate)` is the only primitive used.
* **Modality.** If the window being focused has a mapped modal transient child, the keyboard focus
  goes to the topmost such child instead (after the family raise). Clicking a modal dialog's parent
  therefore raises both and keeps the keys in the dialog. Pointer events still reach the parent
  (minimal modality, question Q3).
* **Fullscreen parent.** The fullscreen branch of `output_elements`
  (`src/backend/render_elements.rs:428-455`) also draws the transient children of the fullscreen
  window (front to back, above the window, below the overlay layer); `pointer_target`
  (`src/decor/mod.rs:1005-1020`) tests them before the fullscreen window. Direct scanout of the
  fullscreen buffer is lost while a dialog is open.
* **Parent closed.** `Skarn::on_window_closed(&Window)`, a new hook called from
  `toplevel_destroyed` (`src/shell.rs:1210`), `remove_x11_window` (`src/xwayland.rs:327`) and the
  XWayland-exit loop (`src/xwayland.rs:629-640`), clears `Transient` on the children, sends
  `parent_closed` on the links whose parent it was, cancels pickers/shortcut dialogs whose parent
  it was (`parent_closed`), and is where the capture subsystem marks its toplevel list dirty.
* **Minimize** (optional, WP-U5 stretch): minimizing a parent minimizes its transient children;
  restoring restores them.

---

## 5. Global shortcuts: compositor side

### 5.1 Chords

`parse_keybind` (`src/config/mod.rs:383-421`) is split:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord { pub logo: bool, pub ctrl: bool, pub alt: bool, pub shift: bool, pub keysym: Keysym /* lower-case */ }

pub fn parse_chord(chord: &str) -> Result<Chord, String>;          // today's parser body; "NUM" is an unknown modifier
pub fn parse_keybind(chord: &str, action: Action) -> Result<Keybind, String>;   // parse_chord + action

impl Chord {
    /// Keybind::matches (src/config/mod.rs:354) moved here; Keybind::matches delegates.
    pub fn matches(&self, mods: &ModifiersState, raw_latin: Option<Keysym>, modified: Keysym) -> bool;
    /// "Super+Ctrl+Alt+Shift+<xkb::keysym_get_name(keysym)>", e.g. "Super+Shift+p".
    pub fn canonical(&self) -> String;
    /// As canonical, single characters upper-cased: "Super+Shift+P", "Ctrl+Alt+Return".
    pub fn describe(&self) -> String;
    /// At least one modifier, or F1..F24 (keysyms F1..F24), or an XF86 keysym (0x1008_0000..=0x1008_FFFF).
    pub fn is_safe(&self) -> bool;
    /// Ctrl+Alt+F1..F12: xkb turns them into XF86Switch_VT_n before any binding sees them.
    pub fn is_vt_switch(&self) -> bool;
}
```

`Keybind` keeps its public fields (`src/config/mod.rs:336-344`) plus a `chord()` accessor, so
`input.rs` and its tests do not change.

### 5.2 Grab registry (`src/portal/shortcuts.rs`)

```rust
pub struct ShortcutGrabs {
    grabs: HashMap<ObjectId, Grab>,
    held: Vec<Held>,                       // keys currently pressed that activated a grab
}
pub struct Grab {
    pub resource: SkarnShortcutV1,
    pub app_id: String,
    pub shortcut_id: String,
    pub chord: Chord,
    pub active: bool,                      // false after rejected
}
struct Held { keycode: Keycode, grab: ObjectId }

pub enum Conflict { Skarn(String /* action, for the dialog */), VtSwitch, App { app_id: String, shortcut_id: String } }

impl ShortcutGrabs {
    /// For register_shortcut: parse → invalid; !is_safe → unsafe; VT switch or a [binds] chord → reserved;
    /// an active grab with the same chord (any app) → taken. Otherwise registered(canonical, describe).
    pub fn validate(&self, trigger: &str, binds: &[Keybind]) -> Result<Chord, RejectReason>;
    /// For the dialog: what `chord` collides with, ignoring the grabs of `except_app`.
    pub fn conflict(&self, chord: &Chord, binds: &[Keybind], except_app: &str) -> Option<Conflict>;
    /// Keyboard filter: the grab this press activates (first registered wins; there are no duplicates).
    pub fn match_press(&self, mods: &ModifiersState, raw_latin: Option<Keysym>, modified: Keysym) -> Option<ObjectId>;
    pub fn press(&mut self, keycode: Keycode, grab: ObjectId, now: Duration);     // sends activated
    pub fn release(&mut self, keycode: Keycode, now: Duration) -> bool;           // sends deactivated; true = swallow
    pub fn release_all(&mut self, now: Duration);                                 // deactivated for every held grab
    pub fn revalidate(&mut self, binds: &[Keybind]);                              // config reload: reserved → rejected
}
```

### 5.3 Key dispatch (`src/input.rs:146-163`)

The filter closure becomes, in order:

1. **Release:** a keycode in `suppressed` (today's path) → `Intercept(None)`; a keycode in
   `grabs.held` → `Intercept(KeyAction::ShortcutUp(keycode))`.
2. **Press, VT switch keysyms** → `Intercept(VtSwitch)` (unchanged; `key_action` checks them first).
3. **Press while a modal UI is up:** only a `[binds]` match whose action is `exit` is intercepted
   (so the user is never trapped); everything else is `Forward`, which delivers it to the UI's
   `KeyboardGrab` (§6.3), never to a client.
4. **Press, `[binds]`** (unchanged).
5. **Press, grabs:** `grabs.match_press(..)` → push the keycode to `suppressed`-like `held` and
   `Intercept(KeyAction::ShortcutDown(keycode, grab))`.
6. Otherwise `Forward`.

The events are sent after `keyboard.input` returns (never inside the filter, which runs with the
keyboard's internal lock held): `ShortcutDown` → `grabs.press(..)`, `ShortcutUp` → `grabs.release(..)`.
Times come from `self.clock.now()` (`Clock<Monotonic>`, CLOCK_MONOTONIC), split into
`tv_sec_hi/lo/tv_nsec`. `activation_token` is null (Skarn has no `xdg_activation_v1`; when it gets
one, a token for the grab's app is minted here).

Deactivation without a key release: `grabs.release_all` on session pause (`src/backend/mod.rs:360`)
and when a modal UI opens (§6.2). The key release that follows is still swallowed (its keycode is
moved to `suppressed`).

Precedence summary: VT switch > `exit` (always) > modal UI > `[binds]` > app grabs > client. There
is no keyboard-shortcuts-inhibit protocol in Skarn yet; when it is added, app grabs must be
inhibited together with `[binds]`.

### 5.4 Config reload

`apply_input_config` (`src/config/mod.rs:632-650`) recompiles `binds`, then calls
`self.portal.grabs.revalidate(&self.binds)`: an active grab whose chord now equals a `[binds]`
chord gets `rejected(reserved)` and becomes inert (the portal marks the entry inactive, keeps it in
its store and emits `ShortcutsChanged` with an empty trigger description, 03 §9.2). Grabs never
steal back from `[binds]`.

---

## 6. The compositor-drawn UI (`src/ui/`)

### 6.1 Layout

```
src/ui/
  mod.rs          Ui: modal manager (queue, host output, open/close, deferred commands, tick)
  grab.rs         UiKeyboardGrab, UiPointerGrab
  kit/mod.rs      Theme, Metrics, Prim, Frame (display list, hits, focus stops), WidgetState, ids
  kit/widgets.rs  card, label, button, switch, tile, chip, badge, section, scroll_view
  kit/paint.rs    Painter: Prim → SkarnRenderElement (stable ids, caches, cropping)
  kit/nav.rs      focus navigation (tab order, spatial arrows), hit testing
  picker.rs       ScreencastPicker: model, layout, input → PickerOutcome
  shortcuts.rs    ShortcutsDialog: rows, capture mode, conflicts → ShortcutsOutcome
  thumbs.rs       ThumbSet: capture thumbnails for visible tiles
  strings.rs      every user-visible string (English; one place to translate later)
  preview.rs      `skarn --ui-preview`: offscreen render of a modal with a synthetic model
```

### 6.2 Modal manager

```rust
pub struct Ui {
    active: Option<ActiveModal>,
    queue: VecDeque<Modal>,                  // max 8
    painter: Painter,
    scrims: HashMap<String, SolidPart>,      // one per output name (stable ids)
    pending: Vec<UiCommand>,                 // executed by `Skarn::ui_apply` from an idle callback
    tick: Option<RegistrationToken>,         // 250 ms model refresh while active
}
pub enum Modal { Picker(ScreencastPicker), Shortcuts(ShortcutsDialog) }
pub struct ActiveModal {
    modal: Modal,
    owner: ModalOwner,                       // Picker(ObjectId) | Shortcuts(ObjectId)
    host: WeakOutput,
    shown_at: Instant,                       // click-jacking guard (500 ms)
    state: WidgetState,                      // hover, pressed, focused, focus_visible, scroll
    frame: Option<Frame>,                    // cached display list; None = dirty
    restore: FocusRestore,                   // keyboard focus before the modal, and what was requested during it
}
pub enum UiCommand { Answer(ModalOwner, Outcome), Close, Repaint(WeakOutput), RepaintAll, Cursor(Option<CursorIcon>) }
```

**Opening** (`Skarn::ui_open(modal, owner, parent)`):

* Unavailable → answer `unavailable` at once: no output, the capability is missing, or 8 queued.
* If a modal is active → push to the queue; done.
* Otherwise: pick the host output: the output showing most of the parent window
  (`space.outputs_for_element`, largest intersection), else the keyboard-focused window's output,
  else the output under the pointer, else the first. Then `start_grabs()` (§6.3),
  `grabs.release_all()`, `ui_cursor = Some(Default)`, arm the tick, `schedule_repaint_all()`
  (the scrim is on every output).

**Closing** (`Skarn::ui_apply` in an idle callback): send the answer through `portal::protocol`,
then, if the queue is not empty, make the next modal active (grabs stay; the host is chosen again);
else `stop_grabs()`, `ui_cursor = None`, `refresh_cursor_status()`, disarm the tick,
`schedule_repaint_all()`.

**Why deferred:** Smithay calls `KeyboardGrab::input` with the keyboard's internal mutex held
(`KeyboardHandle::input_forward`, `smithay-0.7.0/src/input/keyboard/mod.rs:1013-1043`, `guard.with_grab`)
and pointer grab callbacks likewise. Calling `KeyboardHandle::unset_grab`/`set_focus` or
`PointerHandle::unset_grab` from there would deadlock. Grab callbacks therefore only mutate `Ui` and
push `UiCommand`s; `handle.insert_idle(|state| state.ui_apply())` runs them after the dispatch.

**Tick (250 ms):** refresh the active modal's model (outputs, windows, titles), check the parent and
the host output are alive (dead parent → `Cancel(parent_closed)`; dead host → pick a new one),
create/destroy thumbnails for tiles entering/leaving the viewport, mark the frame dirty and repaint
the host if anything changed. Pure diffing; no work when nothing changed.

**Owner removal** (`ui.remove_owner`): the portal destroyed the object (the app closed the request
or the portal died) → drop it from the queue, or close the active modal without an answer.

### 6.3 Input

**Keyboard** (`UiKeyboardGrab`, `smithay::input::keyboard::KeyboardGrab<Skarn>`):

* Start: `restore.previous = keyboard.current_focus()`; `keyboard.set_focus(state, None, serial)`
  (clients get `leave`, so no modifier state goes stale in them; `focus_changed` clears the data
  device focus, `src/state.rs:1175-1181`); `keyboard.set_grab(state, UiKeyboardGrab { start_data }, serial)`.
* `input(data, handle, keycode, key_state, _mods, serial, time)`: `let sym = handle.keysym_handle(keycode)`,
  `let mods = handle.modifier_state()` (both `KeyboardInnerHandle` methods,
  `keyboard/mod.rs:1252,1260`) → `data.ui.key(keycode, key_state, &sym, &mods)`. Nothing is forwarded.
* `set_focus(data, handle, focus, serial)`: **not applied**; stored in `restore.requested`. Every
  focus change requested while the modal is up (a new window mapping, `refocus_topmost`, an
  `exclusive` layer surface, `cycle-window`) ends up here, because `KeyboardHandle::set_focus` routes
  through the active grab (`keyboard/mod.rs:1052-1059`).
* `unset(data)`: if the modal did not end it, another grab replaced ours (nothing in Skarn does
  today; popups check `keyboard.is_grabbed()` and abort, `src/shell.rs:1069-1085`): re-assert in an
  idle callback.
* Stop: `keyboard.unset_grab(state)`; then `keyboard.set_focus(state, restore.requested.unwrap_or(restore.previous)
  .filter(IsAlive::alive), serial)`; if that is `None`, `refocus_topmost(serial)` (`src/state.rs:708`).

Navigation keys (arrows, Tab, PageUp/Down) repeat with the keyboard's repeat settings
(`[general] repeat_delay/rate`) through a calloop timer owned by the grab; clients implement repeat
themselves, the compositor UI must do it too. Other keys do not repeat.

**Pointer** (`UiPointerGrab`, `PointerGrab<Skarn>`, all 16 methods as in `MoveSurfaceGrab`,
`src/shell.rs:258-400`):

* Start: `pointer.set_grab(state, grab, serial, Focus::Clear)` (clients get `leave`; Smithay
  deactivates a pointer lock/confinement when the focus leaves, so a game's locked pointer is freed).
  It replaces an interactive move/resize (its `unset` clears `Skarn::interactive`).
* `motion`: `handle.motion(data, None, event)` (keeps the location up to date for the cursor and
  hit tests), then `data.ui.pointer_motion(event.location)` → hover changes, cursor shape.
* `button`: `handle.button(data, event)` (button bookkeeping), then `data.ui.pointer_button(..)`.
* `axis`: `data.ui.scroll(frame)`. `relative_motion`, gestures, `frame`: swallowed / passed with no focus.
* Stop: `pointer.unset_grab(state, serial, time)`, then a synthetic motion at the current location
  through the normal path (`surface_under` + `pointer.motion`) so the surface under the pointer gets
  `enter` immediately, as `shell::end_grab` already does for moves.

**Guards.** `begin_move`, `begin_client_move`, `begin_resize` (`src/shell.rs:841-910`, also reached
from X11 `_NET_WM_MOVERESIZE`, `src/xwayland.rs:558-600`) return early while `ui.is_modal()`.
`update_keyboard_focus` and `pointer_decoration_press` already return while the pointer or keyboard
is grabbed (`src/input.rs:398-400, 523-525`). Client-started drags cannot start: Smithay's
`start_drag` requires the pointer to hold the grab of the client's serial.

**Cursor.** `Skarn::ui_cursor: Option<CursorIcon>` takes precedence in `refresh_cursor_status`
(`src/state.rs:608-617`): `Pointer` (hand) over tiles, buttons, switches and chips, `Default`
elsewhere, including over the scrim of other outputs.

### 6.4 Rendering and z-order

`render_frame` (`src/backend/surface.rs:586-621`) appends the UI after the pointer and the drag icon:

```
custom = pointer elements ++ drag icon ++ ui.output_elements(output, renderer, decorations, capture, scale, color)
(elements, clear, content) = output_elements(output, space, decorations, custom, renderer, color)
```

so front to back on every output: **pointer › drag icon › modal card (host output only) › scrim ›
overlay layer › (fullscreen window | top layer, windows + decorations, bottom, background)**. The
UI is above the overlay layer on purpose: a client must not be able to cover or imitate the picker.
Because `custom` is the head of both branches of `output_elements`
(`src/backend/render_elements.rs:426` and the fullscreen branch at `:428`), no other change is needed
there. The capture subsystem builds its own element lists without `custom` UI, so neither thumbnails
nor screencasts ever contain the picker, the dialog or the scrim (01 §9.1).

`RenderContext` (`src/backend/surface.rs:528-535`) gains `ui: &'a mut Ui` and `capture: &'a CaptureState`
(for thumbnail views); `render_surface` fills them from disjoint fields of `Skarn` (`:899-906`).

New element variant (`src/backend/render_elements.rs:205-227`, including the `Debug` arm):

```rust
/// A live thumbnail (capture subsystem texture, sRGB SDR).
Thumbnail = ColorManaged<TextureRenderElement<VulkanTexture>>,
```

Element types used by the UI: `Solid` (scrim, card, tiles, rings, switches, buttons),
`Texture` (text, icons, glyphs from `MemoryRenderBuffer`s), `Thumbnail`. All are wrapped with
`ColorManaged::new(.., ImageDescription::SDR_SRGB, output_color)` and rounded with `with_corner`,
exactly like decorations (`src/decor/mod.rs:767-773`). Kind is `Kind::Unspecified` everywhere.

Damage: every primitive has a stable `Id` and a commit counter that only moves on change (§6.5), so
an idle modal produces empty frames (no page flip). Live thumbnails damage only their tiles, at most
15 times a second. Opening/closing damages every output once (scrim). While the scrim is up nothing
on that output can be scanned out directly (it is composited under the scrim); this ends with the
modal. VRR `auto` is unaffected (it follows fullscreen windows).

### 6.5 The widget kit

**Theme** (from the sanitised `DecorationsConfig`, `src/decor/mod.rs:98-155`; rebuilt when
`Decorations::generation` changes):

| Token | Source | Default |
|-------|--------|---------|
| `card` | `active_background`, alpha forced to 255 | `#2b2b31` |
| `tile` | `inactive_background`, alpha 255 | `#1e1e22` |
| `text` / `text_dim` | `active_text` / `inactive_text` | `#ececee` / `#8c8c94` |
| `accent` | `active_border` | `#4c5a78` |
| `on_accent` | black or white, whichever contrasts more with `accent` (WCAG luminance) | white |
| `hover` | `button_hover` | `#ffffff28` |
| `danger` | `close_hover` | `#e0443e` |
| `outline` | `inactive_border` | `#26262c` |
| `scrim` | constant | black, alpha 0.5 |
| `radius` | `corner_radius` clamped to 6..=16 | 10 |
| font | `font`, `bold`; sizes in `u = font_size` (13): title 1.4u bold, body 1.0u, caption 0.9u | |

**Display list.** A dialog's `layout(&Model, &WidgetState, &Metrics) -> Frame` is a pure function:

```rust
pub struct Frame { pub size: Size<i32, Logical>, pub prims: Vec<Prim>, pub hits: Vec<Hit>, pub stops: Vec<FocusStop> }
pub enum Prim {                                   // back to front; every rect is card-local logical
    Fill  { key: PrimKey, rect: Rect, color: Rgba, radii: [f32; 4], clip: Option<Rect> },
    Text  { key: PrimKey, rect: Rect, text: String, style: TextStyle, color: Rgba, align: Align, clip: Option<Rect> },
    Icon  { key: PrimKey, rect: Rect, source: IconSource /* decor::IconSource */, clip: Option<Rect> },
    Glyph { key: PrimKey, rect: Rect, glyph: Glyph, color: Rgba, clip: Option<Rect> },
    Thumb { key: PrimKey, rect: Rect, source: ThumbKey, radii: [f32; 4], clip: Option<Rect> },
}
pub struct Hit { pub id: WidgetId, pub rect: Rect, pub cursor: CursorIcon }
pub struct FocusStop { pub id: WidgetId, pub rect: Rect }
pub type WidgetId = u64;                          // FxHash of a stable key: "tile/output/DP-1", "btn/share"
pub type PrimKey = (WidgetId, u8);                // part index within the widget
```

The frame is cached in `ActiveModal::frame` and rebuilt only when the model, the widget state
(hover/press/focus/scroll/capture mode), the host's logical size or scale, or the theme changed.
Hit testing and focus navigation use the cached frame, so input never re-lays out.

**Widgets** (functions appending to a `Frame`): `card(rect)`, `label(rect, text, style, align)`,
`button(id, rect, label, Primary|Secondary, enabled)`, `switch(id, rect, label, caption, on)`,
`tile(id, rect, TileContent { thumb, placeholder, title, subtitle, icon }, selected)`,
`chip(id, rect, text, state: Normal|Capturing|Conflict|Empty)`, `badge(rect, text)`,
`section(rect, title)`, `scroll_view(id, viewport, content_h, |frame, offset| …)` (pushes `clip =
viewport` onto everything inside and a 4 px scrollbar when the content overflows). Visual states:
hover = `hover` overlay; pressed = `hover` with alpha + 0x30 (as decorations do,
`src/decor/mod.rs:887-890`); selected = 3 px `accent` ring + check badge; keyboard focus (only
after keyboard use, `focus_visible`) = 2 px `text`@60 % ring 3 px outside; disabled = alpha 0.4.
Rings are drawn as a larger rounded fill behind an opaque inner fill (`card`/`tile`), the same
technique the border patches use, so no stroke primitive is needed.

**Painter** (`kit/paint.rs`):

```rust
pub struct Painter {
    solids: HashMap<PrimKey, SolidPart>,                 // decor::SolidPart made pub(crate)
    texts: HashMap<TextKey, (MemoryRenderBuffer, Size<i32, Physical>)>,  // (text, px, bold, color, max_w_px, deco generation)
    icons: HashMap<(u64, u32), Option<(MemoryRenderBuffer, Size<i32, Physical>)>>,
    glyphs: HashMap<(Glyph, u32, Rgba), MemoryRenderBuffer>,
    used: HashSet<…>,                                    // mark & sweep after each paint
}
impl Painter {
    pub fn elements(&mut self, frame: &Frame, origin: Point<i32, Logical> /* card, output-local */, scale: Scale<f64>,
                    renderer: &mut VulkanRenderer, deco: &mut Decorations, thumbs: &ThumbSet, capture: &CaptureState,
                    output_color: &OutputColorState) -> Vec<SkarnRenderElement>;   // front to back
}
```

* Geometry: logical rects become physical with `decor::physical_rect` (both corners rounded, no
  seams at fractional scales, `src/decor/mod.rs:452-463`); text and icons are placed on whole
  physical pixels.
* Text: `Decorations::text_renderer()` (the private `text()` at `src/decor/mod.rs:661` made
  `pub(crate)`), `FontSpec` from the theme at `size × scale` px; `TextRenderer::render(text, spec,
  max_width_px, color)` (`src/decor/text.rs:117`) rasterises once per key; ellipsis for long
  strings. Drawn with `MemoryRenderBufferRenderElement::from_buffer(renderer, loc, buf, alpha,
  Some(src_px), Some(size_logical), Kind::Unspecified)` like titles (`src/decor/mod.rs:805-813`).
  Horizontal/vertical alignment inside `rect` happens here (the layout never measures text; it
  reserves `ceil(size × 1.25)` lines, the same line height `TextRenderer::line_height` uses).
* Icons: `Decorations::icon(&IconSource, px)` (`:703`, made `pub(crate)`) — app icons from the app
  id (`IconLoader::load_for_app_id`, `src/decor/icons.rs:90`), window icons from the window's
  `IconSource` (`with_decoration(window, |d| d.icon_source.clone())`).
* Glyphs: `decor::buttons` is generalised to `render_glyph(Glyph, size, glyph_px, stroke, color)`
  with `Glyph::{Minimize, Maximize, Restore, Close, Check, Monitor, Window, Warning}` sharing the
  segment rasteriser (`src/decor/buttons.rs:54-122`).
* Thumbnails: `capture.thumbnail_view(id)` → `TextureRenderElement::from_texture_render_buffer(loc,
  view.buffer(), None, Some(src), Some(size), Kind::Unspecified)` (smithay-0.7.0
  `element/texture.rs:441`), aspect-fitted and centred in the slot, rounded with `with_corner`.
  Missing view (not rendered yet, source gone) → the placeholder glyph + icon.
* **Cropping** (scroll views): for a prim with `clip`, `visible = rect ∩ clip`; empty → skipped.
  Solids use `visible` as geometry. Textures scale `src` by the visible fraction:
  `src.loc += (visible.loc − rect.loc) × (src.size / rect.size)`,
  `src.size = visible.size × (src.size / rect.size)`, geometry = `visible`. The `CornerClip` keeps
  the *full* rect so rounded corners stay correct when a tile is half scrolled out; `ColorManaged`
  already subtracts only the corner squares that intersect the element (`render_elements.rs:152-165`).
  No shader change is needed.

**Focus navigation** (`kit/nav.rs`): Tab/Shift+Tab walk `stops` in order; arrows pick the stop whose
centre lies in the pressed direction's half-plane minimising `primary distance + 2 × secondary
distance` (browser-style spatial navigation), so the tile grid, the switches and the buttons are one
space. Home/End jump to the first/last stop; PageUp/PageDown scroll the viewport by 80 %; the
focused stop is scrolled into view.

### 6.6 Screencast picker (`src/ui/picker.rs`)

Mock (host 2560×1440 at scale 1.5 → 1707×960 logical; card 1000 wide):

```
┌───────────────────────────────────────────────────────────────────────────────────────┐
│ [icon]  Share your screen                                                             │
│         Firefox wants to share the contents of your screen. Choose what to share.     │
│                                                                                       │
│ SCREENS                                                                               │
│ ┌──────────────────┐ ┌──────────────────┐ ┌──────────────────┐                        │
│ │   live image     │ │   live image   ✓ │ │ live image of    │                        │
│ │   of DP-1        │ │   of HDMI-A-1    │ │ both screens     │                        │
│ ├──────────────────┤ ├──────────────────┤ ├──────────────────┤                        │
│ │ DELL U2723QE     │ │ LG ULTRAGEAR     │ │ All screens      │                        │
│ │ DP-1 · 3840×2160 │ │ HDMI-A-1 · 2560… │ │ DP-1 + HDMI-A-1  │                        │
│ └──────────────────┘ └──────────────────┘ └──────────────────┘                        │
│ WINDOWS                                                                               │
│ ┌──────────────┐ ┌──────────────┐ ┌──────────────┐ ┌──────────────┐ ┌──────────────┐   │
│ │ live window  │ │              │ │              │ │              │ │              │   │
│ ├──────────────┤ …                                                                    │
│ │[i] Title…    │                                                                      │
│ │    App name  │                                                                   ▐  │
│ └──────────────┘                                                                      │
│───────────────────────────────────────────────────────────────────────────────────────│
│ (●) Show cursor    (○) Remember this selection                  [ Cancel ] [ Share ]  │
└───────────────────────────────────────────────────────────────────────────────────────┘
```

**Model** (refreshed by the tick):

```rust
pub struct PickerModel {
    pub request: PickerSpec,                         // copy of the portal's settings (types, multiple, …)
    pub app: AppInfo,                                // id, display name, icon source
    pub outputs: Vec<OutputEntry>,                   // space order (left to right)
    pub workspace: Option<WorkspaceEntry>,           // Some when WORKSPACE allowed and outputs.len() >= 2
    pub windows: Vec<WindowEntry>,                   // stacking order, top first; empty unless WINDOW allowed
    pub selected: Vec<SourceKey>,                    // selection order
    pub cursor_visible: bool, pub remember: bool,
}
pub struct OutputEntry { pub name: String, pub label: String /* model, else make+model, else name */,
                         pub detail: String /* "DP-1 · 3840×2160 · 150%" */, pub logical: Rectangle<i32, Logical> }
pub struct WindowEntry { pub identifier: String, pub window: Window, pub title: String,
                         pub app_label: String, pub icon: IconSource, pub size: Size<i32, Logical> }
```

* Outputs come from `space.outputs()`: `name()`, `physical_properties().make/model`
  (`src/backend/device.rs:374-381`; the model is the EDID monitor name, e.g. "DELL U2723QE"),
  `current_mode()` (pixels), `current_scale().fractional_scale()`.
* Windows come from `capture.toplevels()` (identifier, `&Window`, title, app id; 01 §6 lists
  exactly the windows that can be captured, X11 and minimized ones included), minus windows whose
  client role is `PortalDialog` (the file chooser). App labels: the `.desktop` `Name=` through the new
  `DesktopIndex::name_for(app_id)`, else the app id.
* App info: `set_app` name, else `name_for(app_id)`, else the parent window's app, else none
  ("An application wants to share…").
* Heading by allowed types: monitor/workspace only → "Share your screen"; window only → "Share a
  window"; both → "Share your screen or a window".

**Geometry** (logical px, `u` = body size): card padding 24, max width `min(host_w − 64, 1000)`, min
360; header 48 (icon 40); section title `line(0.9u)` + 8; monitor tiles 232 wide, thumbnail box
`232 / clamp(aspect, 1.0, 3.6)` high, caption two lines (`1.0u` bold, `0.9u` dim) with 8 padding; a
row's thumbnail boxes share the tallest height; workspace tile same size as monitor tiles; window
tiles 196 wide with a 196×124 thumbnail box and two caption lines (icon 16 + title; app label dim);
16 gaps; footer 56 with 36-high buttons (min 96 wide). Columns = `floor((content_w + 16) / (tile_w + 16))`.
The sections scroll when `header + sections + footer` exceeds `host_h − 64`; header and footer stay
fixed. On a tiny output (e.g. 1280×720 at scale 2) tiles shrink to 160/140 wide before scrolling.
The card is centred on the host output (full output rectangle, not the work area).

**Interaction**

| Input | Tile | Switch | Button |
|-------|------|--------|--------|
| click | single: select it (replace); multiple: toggle | toggle | press |
| double click (400 ms) | single: select + Share | — | — |
| Space | as click | toggle | press |
| Enter | single: select + Share; multiple: toggle | toggle | press |
| Ctrl+Enter anywhere | Share | | |
| Esc anywhere | Cancel (`dismissed`) | | |

Rules: "All screens" and the individual screens are mutually exclusive (selecting one kind
deselects the other); windows combine with either when `multiple`. Share is enabled when at least
one selected source is still alive and 500 ms have passed since the card first appeared (U12;
also applies to Enter/double-click). Preselected sources that exist are selected at open and the
first of them gets the initial focus; otherwise the first tile is focused (focus ring hidden until
the keyboard is used). A source that disappears while selected is deselected; if the host output
disappears the card moves to another output keeping its state. An empty window list shows "No
windows are open." with Share disabled when only windows are allowed.

**Answer:** `Share` → `PickerOutcome::Share { sources: selected alive keys in order (windows with
their current logical size), cursor_visible, remember }`; Esc/Cancel → `Cancel(dismissed)`.

### 6.7 Global shortcuts dialog (`src/ui/shortcuts.rs`)

```
┌──────────────────────────────────────────────────────────────┐
│ [icon]  OBS Studio wants to use global shortcuts             │
│         They work in every application. Select a shortcut    │
│         to change it.                                        │
│                                                              │
│ Toggle recording                  NEW  [ Ctrl+Alt+R       ]  │
│ Push to talk                           [ Not assigned     ]  │
│ Toggle stream                          [ Super+R          ]  │
│   ⚠ Used by Skarn: reload-config                             │
│──────────────────────────────────────────────────────────────│
│                                         [ Cancel ] [ Allow ] │
└──────────────────────────────────────────────────────────────┘
```

Configure mode: heading "Shortcuts of OBS Studio", button "Save". Card width 560; rows 44 high
(56 with a conflict line); the row list scrolls past `host_h − 64`.

Row state machine:

```
Idle ──click / Enter / Space──► Capturing ──non-modifier key, chord safe──► Idle (trigger set, conflicts recomputed)
  │                                  │──modifier key: show "Super+Shift+…" live
  │                                  │──unsafe chord: hint "Add Super, Ctrl, Alt or Shift", stay
  │                                  │──Esc (no modifiers): Idle, unchanged
  │                                  └──Backspace/Delete (no modifiers): Idle, unassigned
  └──Backspace/Delete on a focused row: unassigned
```

The captured chord uses `KeysymHandle::raw_latin_sym_or_raw_current_sym()` lowered with
`keysym_to_lower` and the four modifiers of `KeyboardInnerHandle::modifier_state()` — the same
inputs `Chord::matches` uses, so what the user presses is what will match. Conflicts are recomputed
with `grabs.conflict(chord, binds, except_app = dialog.app_id)` and against the other rows; a row in
conflict shows a warning line in `danger` ("Used by Skarn: reload-config", "Switches to virtual
terminal 2", "Used by Firefox: Mute") and **Allow/Save stay disabled while any conflict remains**.
Row initial state: `current_trigger` if present (even if it now conflicts — shown as conflict),
else `preferred_trigger` if valid, safe and free, else unassigned.

Answer: Allow/Save → `ShortcutsOutcome::Done(rows)` → `assigned(id, canonical or "", describe or "")`
for every row in order, then `done`; Esc/Cancel → `cancelled(dismissed)`.

### 6.8 Live thumbnails (`src/ui/thumbs.rs`)

Consumer of `01` §12:

* On open and on every tick: for each tile whose rect intersects the scroll viewport grown by one
  tile height, ensure a thumbnail exists: `capture.thumbnail_create(ThumbnailSpec { source,
  max_size: slot size in host physical pixels, max_fps: 15, paint_cursor: false })`. Tiles further
  away for more than 2 s, removed sources, and all tiles on close → `thumbnail_destroy`.
  A host scale change recreates them with the new size.
* `Skarn::on_capture_thumbnails_updated()` (called by the capture pass/output hook) →
  `schedule_repaint_output(host)` when a modal is active.
* Output thumbnails are rendered from the output's scene without overlays (the host output's
  thumbnail does not show the picker: no hall of mirrors), window thumbnails without decorations
  (like the stream), the workspace thumbnail from the output thumbnails. All SDR sRGB.
* Needed from 01 beyond §12 as written: `ThumbnailView::buffer() -> &TextureRenderBuffer<VulkanTexture>`
  (or `element_with_src`) so scroll-view cropping can pass a `src`; everything else is used as specified.

Frame-rate cap 15 fps and damage-only updates live in the capture subsystem; the UI adds the
visibility rule. 20 window tiles on screen cost ≈ 32 MB of textures (01's estimate) and at most 15
small offscreen renders per second per *changing* source.

### 6.9 Scale, fractional scale, HDR, transforms

* Layout is in integer logical pixels; everything is converted with `physical_rect` at the host
  output's fractional scale, text is rasterised at `size × scale`, icons and glyphs at their physical
  slot size, thumbnails at the slot's physical size — so the UI is sharp at 1.25/1.5/1.75.
* The scrim of each output is built at that output's scale; the card only exists on the host.
* HDR: every UI element is tagged `SDR_SRGB` and converted by the shaders exactly like decorations
  (SDR white = the output's `sdr_white`). Thumbnails are SDR (HDR content clipped, 01 §9.1).
  Known limitation shared with decorations: blending happens in the encoded space, so the 50 %
  scrim darkens a PQ output differently than an SDR one (docs/HDR.md "Blending").
* Output transforms: the UI works in the output's logical (transformed) space; DrmCompositor
  applies the transform, as for decorations.

### 6.10 Edge cases

| Situation | Behaviour |
|-----------|-----------|
| App closes the request (frontend `Request.Close`) | Portal destroys the picker → modal closes (or leaves the queue) silently |
| App's parent window closes | `cancelled(parent_closed)` (queued or visible) |
| App process dies | The frontend closes the request → as above |
| Portal crashes / disconnects | Every object destroyed → modals closed, grabs released, dialog links dropped (children become normal windows); supervisor restarts it |
| Two apps ask at once | FIFO queue; the second modal appears when the first closes; 9th → `unavailable` |
| Output hotplug during the picker | Tiles added/removed at the next tick; a removed selected output is deselected; a removed host moves the card |
| All outputs gone | Answer `unavailable`, close |
| Window list changes | Tiles appear/disappear at the next tick (≤ 250 ms) |
| VT switch away | Modal stays; held shortcuts get `deactivated`; on return the frame is redrawn (`schedule_repaint_device`) |
| Fullscreen game with a locked pointer | Grab clears the pointer focus → lock deactivated; card and scrim composited above the game |
| `exclusive` layer surface (launcher) had the keyboard | Restored when the modal closes (it is `restore.previous`) |
| A client maps a window during the modal | It appears under the scrim; its focus request is stored and applied when the modal closes |
| Config reload during the modal | Theme/fonts change → frame and text caches invalidated; `[binds]` recompiled |
| Super+Shift+E during the modal | Exits (always) |
| Empty `app_id` and no parent | Heading without an application name; generic icon |
| Very long names/titles/descriptions | Ellipsised by `TextRenderer`; protocol caps them at 4096 bytes |
| Text renderer still loading at first open | `text_renderer()` joins the loader thread (as titles do); first frame may take ~100 ms |

---

## 7. Interfaces

### 7.1 Provided by this subsystem

* `skarn_portal_v1` (XML §3.2) and the `skarn-protocols` crate (`portal::v1::{server,client}`).
* `ClientState { role, disconnect, program }`, `ClientRole::{Regular, Portal, PortalDialog, Sandboxed}`,
  `client_role(&Client)`, `is_portal_client(&Client)` (capture globals' `can_view` uses them).
* `Skarn::resolve_parent_window(&str) -> Option<Window>`, `ForeignState::surface_for_handle`,
  `window::x11_window_id`, `window::transient_parent`.
* `zxdg_exporter_v2`/`zxdg_importer_v2` (+ v1) globals.
* `Skarn::on_window_closed(&Window)` hook (capture marks its toplevel list dirty there).
* `Skarn::on_capture_thumbnails_updated()` (repaints the modal's host output).
* `SkarnRenderElement::Thumbnail` variant.
* `config::{Chord, parse_chord}`; `Keybind::chord()`.
* `OutputIdentity { make, model, serial }` in each `Output`'s user data (EDID serial parsed).
* The supervisor's spawn contract (WAYLAND_SOCKET, env, restart, gate) for the portal daemon.
* The UI kit (`ui::kit`) for future compositor UI (e.g. a screen-sharing indicator).

### 7.2 Needed from other subsystems

* **Capture (01):** `capture::init_source(data_init, New<ExtImageCaptureSourceV1>, CaptureSource::Workspace)`;
  `CaptureState::{thumbnail_create, thumbnail_view, thumbnail_destroy, toplevels}` as in 01 §12 plus
  `ThumbnailView::buffer()`; thumbnails and captures never include `custom` UI elements; a
  `cursor_sessions` capability flag; `ClientClass::Denied` for `ClientRole::PortalDialog` on capture globals.
* **Portal daemon (03):** binds `skarn_portal_manager_v1` over the inherited `WAYLAND_SOCKET`;
  applies `export_environment` batches (D-Bus activation + systemd), restarts a stale frontend,
  then sends `ready`; answers `capabilities`; uses `create_dialog_client` (socketpair, fd 3,
  `WAYLAND_SOCKET=3`, `WAYLAND_DISPLAY` removed) instead of a pid-based request; registers grabs only
  for user-assigned triggers; destroys pickers/dialogs when the app closes its request; exits on
  Wayland EOF; exit codes 2/3 as documented.
* **File chooser (04):** connects through `WAYLAND_SOCKET` only (winit 0.30.13 does,
  `platform_impl/linux/mod.rs:736-742`); maps xdg toplevels normally (no parent handling, no
  xdg-foreign); app id `skarn-file-chooser`.

---

## 8. Configuration, environment, documentation

```toml
[general]
# Start xdg-desktop-portal-skarn (screen sharing, file chooser, global shortcuts). It is restarted
# when it crashes; `false` stops it. SKARN_PORTAL=/path/to/binary overrides the binary.
portal = true
```

| Variable | Effect |
|----------|--------|
| `SKARN_PORTAL` | Path of the portal binary (development) |
| `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` | Development only: every client can bind `skarn_portal_manager_v1` (logged as an error on each bind) |
| `SKARN_LIBEXECDIR` (build time) | Where the portal is installed (default `/usr/lib`) |

Documentation updates: README (portal section, picker, shortcuts, file chooser, the `portal` key,
the variables), `config.example.toml`, `docs/ARCHITECTURE.md` (privileged client, UI kit, grabs,
z-order, transient policy), new `docs/PORTAL.md` (protocol notes, sequences, debugging with
`portal-probe`).

---

## 9. Testing strategy

1. **Protocol crate:** `cargo test -p skarn-protocols` runs the §3.6 probe as an integration test
   (privileged vs unprivileged registry, every request/event round-trips, fd passing).
2. **Pure unit tests in Skarn** (no GPU, no KMS): supervisor restart policy with a fake clock
   (codes 0/1/2/3, 5-in-60 s), binary lookup (temp dirs), env batch diffing; `parent_window`
   parsing (`wayland:`, `x11:` with/without `0x`, garbage); foreign handle table
   (export/import/destroy ordering); `centre_over` (smaller, larger, off-output parents);
   `Chord` parse/canonical/describe/`is_safe`/`is_vt_switch` (XDG and Skarn spellings, NUM, bare
   keys, XF86); grab validation and conflicts (with `[binds]`, VT, other apps, same app ignored in
   dialogs), held-key bookkeeping and `release_all`; picker selection rules (single/multiple,
   workspace exclusivity, order, dead sources, guard timing); picker layout at 1.0/1.25/1.5/2.0 and
   small/large hosts (no overlaps, everything inside the card, scroll extents, integer physical
   edges); spatial navigation on grids; painter cropping maths; theme contrast; shortcut capture
   key→chord with modifier-only presses.
3. **Offscreen renders:** `skarn --ui-preview picker out.png 1.5 [hdr]` builds a synthetic model
   (fake outputs/windows, solid-colour fake thumbnails), renders it with the real `Painter` through
   `OutputDamageTracker::render_output` into a GBM dmabuf on the render node (the setup of
   `src/render/selftest.rs:232-345`), reads it back (`copy_framebuffer`/`map_texture`, `:157-170`)
   and writes a PNG (the `png` crate Skarn already links). Assertions: card, scrim and thumbnail
   pixels have the expected colours in SDR and FP16/PQ targets; an idle second render has no damage.
4. **On hardware with a stand-in portal:** `SKARN_PORTAL=target/debug/examples/portal-probe skarn`;
   the probe reads commands on stdin (`pick monitor|window|workspace multiple`, `shortcut <app> <id>
   <trigger>`, `dialog <parent> <cmd…>`) and prints events. Checklist: picker on the right output,
   scrim everywhere, keyboard-only operation, mouse, queueing two pickers, cancel by destroying,
   parent closed, hotplug, fractional scale, HDR output, fullscreen game underneath; shortcut
   activation/deactivation, conflicts, reload; a `foot` spawned as a dialog client over a fullscreen
   parent.
5. **With the real portal:** `ashpd-demo` (ScreenCast, GlobalShortcuts, FileChooser pages), Firefox
   and Chromium `getDisplayMedia`, OBS PipeWire capture with a restore token, GTK 4 and Qt 6 file
   dialogs through the portal.

---

## 10. Work packages (ordered)

Each is sized for one engineer-agent; "tests" is what must pass before it is done.

| ID | Title | Files | Depends on | Tests |
|----|-------|-------|------------|-------|
| WP-U1 | `skarn-protocols` crate + Cargo workspace | `Cargo.toml` (root `[workspace]`, dep), `protocols/{Cargo.toml,build.rs,src/lib.rs,protocols/skarn-portal-v1.xml,tests/roundtrip.rs,examples/portal-probe.rs}` | — | `cargo test -p skarn-protocols`; `cargo build` of the root still passes |
| WP-U2 | Client roles, portal supervisor, env export (+fallback), startup gate, `[general] portal` | `src/state.rs`, `src/portal/{mod.rs,supervisor.rs}`, `src/config/mod.rs`, `src/backend/mod.rs`, `src/xwayland.rs` (DISPLAY export), `src/main.rs`, `Cargo.toml` (rustix `rand` later) | WP-U1 | unit tests (policy, lookup, env diff); manual: `SKARN_PORTAL=portal-probe` connects, sees the global, `pkill` → restart with backoff, `ready` releases `startup` |
| WP-U3 | Manager dispatch: capabilities, output identities (+EDID serial), env events, `ready`, workspace source hook, validated picker/dialog/shortcut requests answered `unavailable` until later WPs | `src/portal/protocol.rs`, `src/state.rs`, `src/backend/{scanner.rs,device.rs}` | WP-U2; capture `init_source` for the workspace bit | EDID serial unit tests (existing scanner test style); probe: every request validated (length/order errors), events in order |
| WP-U4 | In-tree xdg-foreign v2 + v1, parent resolution | `src/foreign.rs`, `src/state.rs`, `src/portal/dialog.rs`, `src/window.rs`, `Cargo.toml` (rustix `rand`) | — | unit tests (handles, table, parsing); manual: GTK 4 app exports, `resolve_parent_window` logs the window; `xdg-desktop-portal-gtk` dialog parented via importer |
| WP-U5 | Dialog clients + transient policy (placement, family raise, modal redirect, fullscreen parent draw/input, `parent`/`parent_closed`, `on_window_closed` hook, optional minimize coupling) | `src/portal/{protocol.rs,dialog.rs}`, `src/shell.rs`, `src/state.rs`, `src/xwayland.rs`, `src/backend/render_elements.rs`, `src/decor/mod.rs` (`pointer_target`) | WP-U3, WP-U4 | `centre_over` unit tests; manual with portal-probe spawning `foot` as a dialog client over normal, maximized, fullscreen and X11 parents |
| WP-U6 | Render/decor plumbing: `Thumbnail` variant, `RenderContext.ui`/`capture`, `custom` extension, `ui_cursor`, `pub(crate)` accessors, `SolidPart` export, `render_glyph`, `DesktopIndex::name_for` | `src/backend/{render_elements.rs,surface.rs}`, `src/state.rs`, `src/decor/{mod.rs,buttons.rs,icons.rs}` | — | existing tests; new glyph and `.desktop` `Name=` tests |
| WP-U7 | Widget kit + `--ui-preview` | `src/ui/kit/{mod.rs,widgets.rs,paint.rs,nav.rs}`, `src/ui/preview.rs`, `src/ui/strings.rs`, `src/main.rs` | WP-U6 | unit tests (cropping, nav, contrast, layout helpers); preview PNGs at 1/1.5/2 SDR+HDR with pixel assertions |
| WP-U8 | Modal manager, grabs, input integration (filter, guards, focus restore, key repeat, deferred commands, tick, scrim) | `src/ui/{mod.rs,grab.rs}`, `src/input.rs`, `src/shell.rs`, `src/state.rs`, `src/backend/surface.rs` | WP-U7 | queue/lifecycle unit tests with a fake clock; manual: probe opens a demo modal; keyboard never reaches clients; focus restored (window, layer, none); Super+Shift+E and VT switch work |
| WP-U9 | Screencast picker (placeholders for thumbnails) | `src/ui/picker.rs`, `src/portal/protocol.rs` | WP-U3, WP-U8 | model/selection/layout unit tests; preview PNGs; manual with probe: every interaction row of §6.6, parent closed, destroy while queued/visible, hotplug |
| WP-U10 | Live thumbnails | `src/ui/thumbs.rs`, `src/ui/kit/paint.rs`, `src/ui/picker.rs` | WP-U9; capture §12 thumbnails | visibility/hysteresis unit tests; manual: tiles live at ≤15 fps, no mirror of the picker, CPU/GPU time logged at `debug` |
| WP-U11 | Shortcut grabs (Chord refactor, validation, registry, dispatch, `release_all`, revalidate on reload) | `src/config/mod.rs`, `src/portal/{shortcuts.rs,protocol.rs}`, `src/input.rs`, `src/backend/mod.rs` | WP-U3 | Chord/grab unit tests; existing `input.rs`/`config` tests unchanged; manual with probe: activation times, swallowed keys, `[binds]` precedence, reload rejects |
| WP-U12 | Shortcuts dialog | `src/ui/shortcuts.rs`, `src/portal/protocol.rs` | WP-U8, WP-U11 | capture-mode/conflict unit tests; preview PNG; manual with probe in both modes |
| WP-U13 | Documentation | `README.md`, `config.example.toml`, `docs/ARCHITECTURE.md`, `docs/PORTAL.md` | all | `skarn --check-config config.example.toml` passes |

Parallelism: WP-U4 and WP-U6 can start with WP-U1; WP-U11 can run beside WP-U7–U9.

---

## 11. Risks and open questions

**Risks**

1. *Seat-lock re-entrancy* (§6.2): a grab callback that calls a `KeyboardHandle`/`PointerHandle`
   method deadlocks the compositor. Mitigation: grab callbacks only mutate `Ui`; a code review rule
   and a debug assertion (`ui.in_grab_callback` flag checked by `ui_apply`).
2. *Focus regressions* from the transient family raise and modal redirect in `focus_window`, which
   every focus path uses. Mitigation: pure family-ordering helper with unit tests; manual matrix.
3. *xdg-foreign correctness* (protocol errors kill GTK/Qt apps). Mitigation: port Smithay's handler
   closely (`smithay-0.7.0/src/wayland/xdg_foreign/handlers.rs`), test with GTK 3/4 and Qt 6.
4. *A stale `xdg-desktop-portal` frontend* started before Skarn's portal never shows ScreenCast;
   depends on the portal's restart logic (03 §3.4), which retargets a frontend shared by two
   sessions of the same user.
5. *Thumbnail cost* with dozens of windows: bounded by visibility, 15 fps and damage-only updates in
   the capture subsystem; needs measuring on the target GPU.
6. *System-modal UI* blocks every application while it is up (by design; Esc always works).
7. *Dev switch* `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1` opens screen capture consent bypass if left on;
   it is loud, but still a footgun.
8. English-only strings, no screen reader support, single-line text only (long descriptions are
   ellipsised).

**Questions for the user**

* Q1: Should the screencast picker be system-modal (all input goes to it until answered, as
  designed) or a non-blocking dim overlay that lets other windows keep working?
* Q2: When an app's shortcut collides with one of your `[binds]`, Skarn's binding always wins and
  the app's shortcut is refused/unassigned (designed). Do you want the opposite to be possible?
* Q3: For the modal file chooser: focus redirect + always above its parent (designed), or also block
  mouse input to the parent window?
* Q4: The "All screens" tile is offered only with two or more monitors, and thumbnails refresh at up
  to 15 fps: OK?
