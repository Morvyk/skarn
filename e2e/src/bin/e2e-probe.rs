//! `e2e-probe`: protocol probes for the end-to-end tests (04 §4.5), each printing JSON lines.
//!
//! ```text
//! e2e-probe outputs                                     the wl_output globals: their names
//! e2e-probe layer --output NAME [--namespace NS] [--height N] [--colour RRGGBB] [--background --fill]
//!                 [--split RRGGBB RRGGBB] [--alpha A] [--bg-effect X,Y,W,H[;…]]
//!                                                       a layer-shell bar until it is closed
//! e2e-probe toplevels                                   ext-foreign-toplevel-list: the windows
//! e2e-probe wlr-toplevels [--activate APP_ID]           wlr-foreign-toplevel: the handles
//! e2e-probe ext-workspaces [--activate NAME]            ext-workspace: groups and workspaces
//! e2e-probe lock [--colour RRGGBB]                      ext-session-lock: lock, hold, unlock
//! e2e-probe idle --timeout-ms N                         ext-idle-notify: idled and resumed
//! e2e-probe export-frame (--app-id A | --title T) --out PATH
//!                                                       hyprland-toplevel-export: one frame
//! e2e-probe capture-output --output NAME --out PATH [--cursor]
//!                                                       ext-image-copy-capture: one frame
//! e2e-probe screencopy --output NAME --out PATH [--cursor] [--region X,Y,W,H] [--version N]
//!                      [--damage]                       wlr-screencopy: one frame, as it comes
//! e2e-probe output-management [--output NAME (--off | [--on] [--scale S] [--position X,Y]
//!                              [--mode WxH@MHZ])] [--test]
//!                                                       wlr-output-management: the heads, and
//!                                                       one configuration applied (or tested)
//! e2e-probe clip-set --mime M (--data TEXT | --file PATH) [--mime M2 (--data … | --file …)]…
//!                                                       wlr-data-control: own the clipboard
//! e2e-probe clip-get [--mime M] [--out PATH]            wlr-data-control: read the clipboard
//! e2e-probe bus-owners --out FILE NAME…                 the session bus: who owns each name
//! e2e-probe canary FILE                                 writes FILE and exits
//! ```
//!
//! The one-shot commands print what they found and exit 0; a failure prints `{"error": …}` and
//! exits 1. `clip-set` (04 §2.6.2) offers the types in the order given and prints
//! `{"event":"set","mimes":[…]}` once it owns the clipboard, `{"event":"sent","mime":M}` for each
//! read, and `{"event":"cancelled"}` when another owner replaces it, and then exits 0: it serves
//! until then. `clip-get` prints `{"mimes":[…],"mime":M,"bytes":N,"text":…}` (`text` is `null`
//! when the content is not UTF-8; `--out` writes the bytes), or `{"mimes":[],"mime":null}` when
//! nothing owns the clipboard; without `--mime` it reads the first text type offered, else the
//! first type. Both use wlr-data-control, which Skarn offers to regular clients ([S1 §1.2]), so
//! neither needs the keyboard focus. `bus-owners` (PN-38, run from `[general] startup`) writes a
//! line `NAME PID` (`NAME none` when nobody owns it) for each name on the session bus of
//! `DBUS_SESSION_BUS_ADDRESS`, replacing FILE at once when all are known, and prints
//! `{"owners":{NAME:PID|null}}`. `canary` (PN-39, the `Exec` of a fake activation file) writes FILE
//! and exits. Neither of the last two connects to the compositor. `lock` prints `{"event":"locked"}` once the compositor confirms the lock (its lock
//! surfaces, one an output, painted in `--colour`), then holds the lock until a line `unlock` on
//! stdin: a probe killed while it holds the lock leaves the session locked, as a crashed locker
//! must; meanwhile it prints the keys its lock surfaces get (`{"event":"key","key":N,"state":
//! "pressed"|"released"}`, evdev codes). `layer --split A B` paints its left half (columns
//! `x < width / 2`) in A and the rest in B (a "wallpaper" with an edge for the blur scenarios),
//! `--alpha A` (0 to 1) makes the buffer Argb8888 at that uniform premultiplied alpha (the byte is
//! `round(A * 255)`), and `--bg-effect` asks `ext_background_effect_v1` for a blur region
//! (surface-local rectangles, `;` between them) before the first commit; a compositor without
//! that global gets `{"event":"bg-effect","status":"unsupported"}` and the probe carries on
//! (`{"event":"bg-effect","status":"set","regions":[[x,y,w,h],…]}` when the request was made;
//! `{"event":"bg-effect-capabilities","flags":N,"blur":bool}` for the manager's capabilities).
//! `layer` prints `{"event":"configured",…}` and `{"event":"closed"}` (then exits 0) when
//! the compositor closes it, as it does when its output goes. `idle` prints `{"event":"idled"}`
//! and `{"event":"resumed"}` until it is killed.

use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use skarn_e2e::wl::hyprland_toplevel_export::{
    hyprland_toplevel_export_frame_v1::{self, HyprlandToplevelExportFrameV1},
    hyprland_toplevel_export_manager_v1::HyprlandToplevelExportManagerV1,
};
use skarn_e2e::wl::{self, ShmBuffer, StdinLines, arg_value, emit};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_keyboard, wl_keyboard::WlKeyboard, wl_output,
    wl_output::WlOutput, wl_region::WlRegion, wl_registry::WlRegistry, wl_seat::WlSeat, wl_shm, wl_shm::WlShm,
    wl_shm_pool::WlShmPool, wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self, ExtSessionLockV1},
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
    ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};
use wayland_protocols_plasma::blur::client::{
    org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

/// How long a one-shot command waits for the compositor.
const TIMEOUT: Duration = Duration::from_secs(10);

/// A window of ext-foreign-toplevel-list.
#[derive(Default)]
struct ExtToplevel {
    identifier: String,
    title: String,
    app_id: String,
    done: bool,
    closed: bool,
}

/// A wlr-foreign-toplevel handle.
#[derive(Default)]
struct WlrToplevel {
    title: String,
    app_id: String,
    states: Vec<&'static str>,
    outputs: Vec<WlOutput>,
    done: bool,
    closed: bool,
}

/// An ext-workspace group.
#[derive(Default)]
struct Group {
    outputs: Vec<WlOutput>,
    workspaces: Vec<ExtWorkspaceHandleV1>,
    removed: bool,
}

/// An ext-workspace workspace.
#[derive(Default)]
struct Workspace {
    id: Option<String>,
    name: String,
    coordinates: Vec<u32>,
    state: u32,
    removed: bool,
}

/// A frame being captured (either protocol).
#[derive(Default)]
struct Capture {
    size: Option<(u32, u32)>,
    shm_formats: Vec<wl_shm::Format>,
    /// hyprland-toplevel-export gives the format with the size.
    export_buffer: Option<(wl_shm::Format, u32, u32, u32)>,
    constraints_done: bool,
    ready: bool,
    failed: Option<String>,
    y_invert: bool,
    /// wlr-screencopy: the frame named a dma-buf format too, and the damage it was told.
    dmabuf_offered: bool,
    damage: Vec<[u32; 4]>,
}

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, String)>,
    ext_toplevels: Vec<(ExtForeignToplevelHandleV1, ExtToplevel)>,
    wlr_toplevels: Vec<(ZwlrForeignToplevelHandleV1, WlrToplevel)>,
    groups: Vec<(ExtWorkspaceGroupHandleV1, Group)>,
    workspaces: Vec<(ExtWorkspaceHandleV1, Workspace)>,
    workspaces_done: u32,
    locked: bool,
    lock_finished: bool,
    lock_surfaces: Vec<(ExtSessionLockSurfaceV1, WlSurface, Option<ShmBuffer>)>,
    /// The colour of lock surfaces and of the layer surface.
    lock_colour: [u8; 3],
    layer_surface: Option<WlSurface>,
    layer_buffer: Option<ShmBuffer>,
    /// `layer --split`: the colour of the right half (`lock_colour` is the left).
    layer_split: Option<[u8; 3]>,
    /// `layer --alpha`: the byte of the uniform premultiplied alpha.
    layer_alpha: Option<u8>,
    layer_closed: bool,
    /// Keeps the `--bg-effect` object alive for as long as the layer surface.
    effects: wl::EffectClient,
    shm: Option<WlShm>,
    capture: Capture,
    clipboard: Clipboard,
    management: Management,
}

/// What wlr-output-management told.
#[derive(Default)]
struct Management {
    heads: Vec<(ZwlrOutputHeadV1, ManagedHead)>,
    /// Each mode's width, height and refresh (mHz).
    modes: Vec<(ZwlrOutputModeV1, [i32; 3])>,
    /// The serials of the `done` events.
    done: Vec<u32>,
    /// `succeeded`, `failed` or `cancelled`.
    result: Option<&'static str>,
}

#[derive(Default)]
struct ManagedHead {
    name: String,
    modes: Vec<ZwlrOutputModeV1>,
    enabled: bool,
    current_mode: Option<ZwlrOutputModeV1>,
    position: Option<(i32, i32)>,
    scale: Option<f64>,
    finished: bool,
}

impl Management {
    fn mode(&self, mode: &ZwlrOutputModeV1) -> [i32; 3] {
        self.modes.iter().find(|(known, _)| known == mode).map_or([0; 3], |(_, numbers)| *numbers)
    }

    fn json(&self) -> Value {
        let heads: Vec<Value> = self
            .heads
            .iter()
            .filter(|(_, head)| !head.finished)
            .map(|(_, head)| {
                json!({
                    "name": head.name,
                    "enabled": head.enabled,
                    "modes": head.modes.iter().map(|mode| self.mode(mode)).collect::<Vec<_>>(),
                    "mode": head.current_mode.as_ref().filter(|_| head.enabled).map(|mode| self.mode(mode)),
                    "position": head.position.filter(|_| head.enabled).map(|(x, y)| [x, y]),
                    "scale": head.scale.filter(|_| head.enabled),
                })
            })
            .collect();
        json!({ "serial": self.done.last(), "heads": heads })
    }
}

/// The clipboard as wlr-data-control shows it, and what `clip-set` serves.
#[derive(Default)]
struct Clipboard {
    /// Each offer the device introduced, with the types it announced.
    offers: Vec<(ZwlrDataControlOfferV1, Vec<String>)>,
    /// The clipboard's offer once the device said which (`Some(None)`: nobody owns it).
    selection: Option<Option<ZwlrDataControlOfferV1>>,
    /// `clip-set`'s types and their content, in the order offered.
    served: Vec<(String, Vec<u8>)>,
    /// `clip-set`'s source was replaced.
    cancelled: bool,
    /// The compositor withdrew the device.
    finished: bool,
}

impl State {
    fn output_name(&self, output: &WlOutput) -> String {
        self.outputs
            .iter()
            .find(|(o, _)| o == output)
            .map(|(_, name)| name.clone())
            .unwrap_or_default()
    }
}

type Queue = EventQueue<State>;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("e2e-probe: {err}");
            emit(json!({ "error": err }));
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let command = args
        .first()
        .map(String::as_str)
        .ok_or("no command (see the source's docs)")?;
    // These need no compositor: `canary` runs as a D-Bus activation's `Exec`, where there may be
    // no Wayland display at all.
    match command {
        "bus-owners" => return bus_owners(args),
        "canary" => return canary(args),
        _ => {}
    }
    let conn = Connection::connect_to_env().map_err(|err| format!("cannot connect: {err}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn).map_err(|err| err.to_string())?;
    let qh = queue.handle();
    let mut state = State::default();
    // The outputs' names, which several commands report.
    for global in globals.contents().clone_list() {
        if global.interface == WlOutput::interface().name && global.version >= 4 {
            let output: WlOutput = globals.registry().bind(global.name, 4, &qh, ());
            state.outputs.push((output, String::new()));
        }
    }
    roundtrip(&mut queue, &mut state)?;
    match command {
        "outputs" => {
            let names: Vec<&str> = state.outputs.iter().map(|(_, name)| name.as_str()).collect();
            emit(json!({ "outputs": names }));
            Ok(())
        }
        "layer" => layer(args, &conn, &globals, &mut queue, &mut state),
        "toplevels" => toplevels(&globals, &mut queue, &mut state),
        "wlr-toplevels" => wlr_toplevels(args, &globals, &mut queue, &mut state),
        "ext-workspaces" => ext_workspaces(args, &globals, &mut queue, &mut state),
        "lock" => lock(args, &conn, &globals, &mut queue, &mut state),
        "idle" => idle(args, &globals, &mut queue, &mut state),
        "export-frame" => export_frame(args, &conn, &globals, &mut queue, &mut state),
        "capture-output" => capture_output(args, &conn, &globals, &mut queue, &mut state),
        "screencopy" => screencopy(args, &conn, &globals, &mut queue, &mut state),
        "output-management" => output_management(args, &conn, &globals, &mut queue, &mut state),
        "clip-set" => clip_set(args, &conn, &globals, &mut queue, &mut state),
        "clip-get" => clip_get(args, &conn, &globals, &mut queue, &mut state),
        other => Err(format!("unknown command {other:?}")),
    }
}

fn roundtrip(queue: &mut Queue, state: &mut State) -> Result<(), String> {
    queue.roundtrip(state).map(|_| ()).map_err(|err| err.to_string())
}

/// Dispatches until `done` holds, failing after [`TIMEOUT`].
fn wait(
    conn: &Connection,
    queue: &mut Queue,
    state: &mut State,
    what: &str,
    done: impl Fn(&State) -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + TIMEOUT;
    while !done(state) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("timed out waiting for {what}"));
        }
        wl::dispatch_timeout(conn, queue, state, Some(left))?;
    }
    Ok(())
}

fn bind<I>(globals: &GlobalList, qh: &QueueHandle<State>, version: std::ops::RangeInclusive<u32>) -> Result<I, String>
where
    I: Proxy + 'static,
    State: Dispatch<I, ()>,
{
    globals
        .bind(qh, version, ())
        .map_err(|err| format!("{} is not offered: {err}", I::interface().name))
}

fn toplevels(globals: &GlobalList, queue: &mut Queue, state: &mut State) -> Result<(), String> {
    let _list: ExtForeignToplevelListV1 = bind(globals, &queue.handle(), 1..=1)?;
    roundtrip(queue, state)?;
    roundtrip(queue, state)?;
    for (_, toplevel) in state.ext_toplevels.iter().filter(|(_, t)| t.done && !t.closed) {
        emit(json!({ "toplevel": {
            "identifier": toplevel.identifier,
            "title": toplevel.title,
            "app_id": toplevel.app_id,
        }}));
    }
    Ok(())
}

fn wlr_toplevels(args: &[String], globals: &GlobalList, queue: &mut Queue, state: &mut State) -> Result<(), String> {
    let qh = queue.handle();
    let _manager: ZwlrForeignToplevelManagerV1 = bind(globals, &qh, 3..=3)?;
    roundtrip(queue, state)?;
    roundtrip(queue, state)?;
    let print = |state: &State| {
        for (_, toplevel) in state.wlr_toplevels.iter().filter(|(_, t)| t.done && !t.closed) {
            let outputs: Vec<String> = toplevel.outputs.iter().map(|o| state.output_name(o)).collect();
            emit(json!({ "toplevel": {
                "title": toplevel.title,
                "app_id": toplevel.app_id,
                "states": toplevel.states,
                "outputs": outputs,
            }}));
        }
    };
    print(state);
    if let Some(app_id) = arg_value(args, "--activate") {
        let seat: WlSeat = bind(globals, &qh, 1..=7)?;
        let handle = state
            .wlr_toplevels
            .iter()
            .find(|(_, t)| t.app_id == app_id && !t.closed)
            .map(|(h, _)| h.clone())
            .ok_or_else(|| format!("no toplevel with app id {app_id:?}"))?;
        handle.activate(&seat);
        roundtrip(queue, state)?;
        roundtrip(queue, state)?;
        emit(json!({ "activated": app_id }));
        print(state);
    }
    Ok(())
}

fn workspaces_json(state: &State) -> Value {
    let workspace = |handle: &ExtWorkspaceHandleV1| {
        let (_, w) = state.workspaces.iter().find(|(h, _)| h == handle)?;
        let mut states = Vec::new();
        for (bit, name) in [(1, "active"), (2, "urgent"), (4, "hidden")] {
            if w.state & bit != 0 {
                states.push(name);
            }
        }
        Some(json!({ "id": w.id, "name": w.name, "coordinates": w.coordinates, "state": states }))
    };
    let groups: Vec<Value> = state
        .groups
        .iter()
        .filter(|(_, g)| !g.removed)
        .map(|(_, g)| {
            let outputs: Vec<String> = g.outputs.iter().map(|o| state.output_name(o)).collect();
            let workspaces: Vec<Value> = g.workspaces.iter().filter_map(workspace).collect();
            json!({ "outputs": outputs, "workspaces": workspaces })
        })
        .collect();
    let all: Vec<Value> = state
        .workspaces
        .iter()
        .filter(|(_, w)| !w.removed)
        .filter_map(|(h, _)| workspace(h))
        .collect();
    json!({ "groups": groups, "workspaces": all })
}

fn ext_workspaces(args: &[String], globals: &GlobalList, queue: &mut Queue, state: &mut State) -> Result<(), String> {
    let manager: ExtWorkspaceManagerV1 = bind(globals, &queue.handle(), 1..=1)?;
    roundtrip(queue, state)?;
    roundtrip(queue, state)?;
    if state.workspaces_done == 0 {
        return Err("the manager sent no done".into());
    }
    emit(workspaces_json(state));
    if let Some(name) = arg_value(args, "--activate") {
        let handle = state
            .workspaces
            .iter()
            .find(|(_, w)| w.name == name && !w.removed)
            .map(|(h, _)| h.clone())
            .ok_or_else(|| format!("no workspace named {name:?}"))?;
        let seen = state.workspaces_done;
        handle.activate();
        manager.commit();
        let deadline = Instant::now() + TIMEOUT;
        while state.workspaces_done == seen {
            if Instant::now() >= deadline {
                return Err("no done after the activation".into());
            }
            roundtrip(queue, state)?;
        }
        emit(workspaces_json(state));
    }
    Ok(())
}

fn lock(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    state.lock_colour = wl::parse_colour(arg_value(args, "--colour").unwrap_or("202020"))?;
    state.shm = Some(bind(globals, &qh, 1..=1)?);
    let compositor: WlCompositor = bind(globals, &qh, 4..=6)?;
    let manager: ExtSessionLockManagerV1 = bind(globals, &qh, 1..=1)?;
    // What reaches the lock surfaces, for the input gate's scenario (IPC-9).
    let seat: WlSeat = bind(globals, &qh, 1..=7)?;
    let _keyboard = seat.get_keyboard(&qh, ());
    let lock = manager.lock(&qh, ());
    let outputs: Vec<WlOutput> = state.outputs.iter().map(|(o, _)| o.clone()).collect();
    for output in outputs {
        let surface = compositor.create_surface(&qh, ());
        let lock_surface = lock.get_lock_surface(&surface, &output, &qh, ());
        state.lock_surfaces.push((lock_surface, surface, None));
    }
    wait(conn, queue, state, "locked", |s| s.locked || s.lock_finished)?;
    if state.lock_finished {
        return Err("the compositor refused the lock (finished)".into());
    }
    emit(json!({ "event": "locked" }));
    let mut stdin = StdinLines::default();
    loop {
        let lines = wl::dispatch_with_stdin(conn, queue, state, &mut stdin, None)?;
        if state.lock_finished {
            emit(json!({ "event": "finished" }));
            return Ok(());
        }
        if lines.iter().any(|line| line == "unlock") {
            break;
        }
    }
    lock.unlock_and_destroy();
    roundtrip(queue, state)?;
    emit(json!({ "event": "unlocked" }));
    Ok(())
}

fn layer(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    let name = arg_value(args, "--output").ok_or("layer needs --output")?;
    let namespace = arg_value(args, "--namespace").unwrap_or("skarn-e2e");
    let height: u32 = arg_value(args, "--height")
        .unwrap_or("30")
        .parse()
        .map_err(|_| "bad --height")?;
    state.lock_colour = wl::parse_colour(arg_value(args, "--colour").unwrap_or("204080"))?;
    if let Some(colours) = wl::arg_values(args, "--split", 2) {
        state.lock_colour = wl::parse_colour(colours[0])?;
        state.layer_split = Some(wl::parse_colour(colours[1])?);
    } else if wl::has_flag(args, "--split") {
        return Err("--split takes two colours (RRGGBB RRGGBB)".into());
    }
    state.layer_alpha = arg_value(args, "--alpha").map(wl::parse_alpha).transpose()?;
    let output = state
        .outputs
        .iter()
        .find(|(_, n)| n == name)
        .map(|(o, _)| o.clone())
        .ok_or_else(|| format!("no output {name}"))?;
    state.shm = Some(bind(globals, &qh, 1..=1)?);
    let compositor: WlCompositor = bind(globals, &qh, 4..=6)?;
    let shell: ZwlrLayerShellV1 = bind(globals, &qh, 1..=4)?;
    let surface = compositor.create_surface(&qh, ());
    // `--background` (with `--fill`) is a wallpaper client: the Background layer, the whole output.
    let kind = if wl::has_flag(args, "--background") {
        zwlr_layer_shell_v1::Layer::Background
    } else {
        zwlr_layer_shell_v1::Layer::Top
    };
    let layer = shell.get_layer_surface(&surface, Some(&output), kind, namespace.into(), &qh, ());
    if wl::has_flag(args, "--fill") {
        layer.set_size(0, 0);
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
    } else {
        layer.set_size(0, height);
        layer.set_anchor(Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(height as i32);
    }
    // Before the first commit, so the request is part of the state the first buffer applies.
    if let Some(text) = arg_value(args, "--bg-effect") {
        let mut effects = wl::EffectClient::bind::<State>(globals, &qh);
        emit(effects.bg_effect(&compositor, &surface, &qh, &wl::BgEffect::parse(text)?));
        state.effects = effects;
    }
    surface.commit();
    state.layer_surface = Some(surface);
    while !state.layer_closed {
        wl::dispatch_timeout(conn, queue, state, None)?;
    }
    emit(json!({ "event": "closed" }));
    Ok(())
}

fn idle(args: &[String], globals: &GlobalList, queue: &mut Queue, state: &mut State) -> Result<(), String> {
    let qh = queue.handle();
    let timeout: u32 = arg_value(args, "--timeout-ms")
        .ok_or("idle needs --timeout-ms")?
        .parse()
        .map_err(|_| "bad --timeout-ms")?;
    let seat: WlSeat = bind(globals, &qh, 1..=7)?;
    let notifier: ExtIdleNotifierV1 = bind(globals, &qh, 1..=2)?;
    let _notification = notifier.get_idle_notification(timeout, &seat, &qh, ());
    emit(json!({ "event": "armed", "timeout_ms": timeout }));
    loop {
        queue.blocking_dispatch(state).map_err(|err| err.to_string())?;
    }
}

/// The types `clip-get` prefers when none is asked for, best first: what a paste of text takes.
const TEXT_TYPES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];

/// The most `clip-get` reads: the largest selection a scenario sets is a small PNG.
const CLIP_LIMIT: usize = 64 << 20;

/// `clip-set`'s arguments: each `--mime` with the `--data` or `--file` that follows it, in order.
fn clip_set_args(args: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut types: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        let mut value = || rest.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--mime" => {
                let mime = value()?;
                if mime.is_empty() || types.iter().any(|(m, _)| m == mime) {
                    return Err(format!("bad or repeated --mime {mime:?}"));
                }
                types.push((mime.clone(), None));
            }
            "--data" | "--file" => {
                let content = match arg.as_str() {
                    "--data" => value()?.clone().into_bytes(),
                    _ => {
                        let path = value()?;
                        std::fs::read(path).map_err(|err| format!("cannot read {path}: {err}"))?
                    }
                };
                match types.last_mut() {
                    Some((_, slot @ None)) => *slot = Some(content),
                    _ => return Err(format!("{arg} must follow a --mime of its own")),
                }
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if types.is_empty() {
        return Err("clip-set needs --mime M --data TEXT (or --file PATH)".into());
    }
    types
        .into_iter()
        .map(|(mime, content)| {
            content
                .map(|c| (mime.clone(), c))
                .ok_or(format!("--mime {mime} has no content"))
        })
        .collect()
}

/// The type `clip-get` reads from `offered`: `wanted`, else the first text type, else the first.
fn clip_type<'a>(offered: &'a [String], wanted: Option<&str>) -> Result<&'a str, String> {
    if let Some(wanted) = wanted {
        return offered
            .iter()
            .find(|mime| *mime == wanted)
            .map(String::as_str)
            .ok_or_else(|| format!("the clipboard offers no {wanted:?} (it offers {offered:?})"));
    }
    TEXT_TYPES
        .iter()
        .find_map(|text| offered.iter().find(|mime| mime == text))
        .or(offered.first())
        .map(String::as_str)
        .ok_or_else(|| "the clipboard offers no type".into())
}

/// A wlr-data-control device of the seat, once the compositor has said what the clipboard is.
fn data_device(
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(ZwlrDataControlManagerV1, ZwlrDataControlDeviceV1), String> {
    let qh = queue.handle();
    let seat: WlSeat = bind(globals, &qh, 1..=7)?;
    let manager: ZwlrDataControlManagerV1 = bind(globals, &qh, 1..=2)?;
    let device = manager.get_data_device(&seat, &qh, ());
    // The device sends the current selection at once (its offer first).
    roundtrip(queue, state)?;
    Ok((manager, device))
}

fn clip_set(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    state.clipboard.served = clip_set_args(args)?;
    let qh = queue.handle();
    let (manager, device) = data_device(globals, queue, state)?;
    let source = manager.create_data_source(&qh, ());
    for (mime, _) in &state.clipboard.served {
        source.offer(mime.clone());
    }
    device.set_selection(Some(&source));
    roundtrip(queue, state)?;
    if state.clipboard.cancelled || state.clipboard.finished {
        return Err("the compositor did not take the selection".into());
    }
    let mimes: Vec<&str> = state.clipboard.served.iter().map(|(m, _)| m.as_str()).collect();
    emit(json!({ "event": "set", "mimes": mimes }));
    while !state.clipboard.cancelled && !state.clipboard.finished {
        wl::dispatch_timeout(conn, queue, state, None)?;
    }
    source.destroy();
    emit(json!({ "event": "cancelled" }));
    Ok(())
}

fn clip_get(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    data_device(globals, queue, state)?;
    wait(conn, queue, state, "the device's selection", |s| {
        s.clipboard.selection.is_some() || s.clipboard.finished
    })?;
    let Some(Some(offer)) = state.clipboard.selection.clone() else {
        emit(json!({ "mimes": [], "mime": null }));
        return Ok(());
    };
    let offered = state
        .clipboard
        .offers
        .iter()
        .find(|(o, _)| *o == offer)
        .map(|(_, mimes)| mimes.clone())
        .unwrap_or_default();
    let mime = clip_type(&offered, arg_value(args, "--mime"))?;
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(|err| err.to_string())?;
    offer.receive(mime.to_owned(), write.as_fd());
    conn.flush().map_err(|err| err.to_string())?;
    // Only the owner holds a write end now, so the read ends when it has written everything.
    drop(write);
    let bytes = read_to_end(read, CLIP_LIMIT, TIMEOUT)?;
    if let Some(out) = arg_value(args, "--out") {
        std::fs::write(out, &bytes).map_err(|err| format!("cannot write {out}: {err}"))?;
    }
    let text = std::str::from_utf8(&bytes).ok();
    emit(json!({ "mimes": offered, "mime": mime, "bytes": bytes.len(), "text": text }));
    Ok(())
}

/// Reads `fd` to its end, at most `limit` bytes, failing when a read waits longer than `timeout`
/// (an owner that never writes).
fn read_to_end(fd: OwnedFd, limit: usize, timeout: Duration) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut file = std::fs::File::from(fd);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("timed out reading the selection".into());
        }
        let mut fds = [rustix::event::PollFd::new(&file, rustix::event::PollFlags::IN)];
        let timespec = rustix::event::Timespec {
            tv_sec: left.as_secs() as i64,
            tv_nsec: i64::from(left.subsec_nanos()),
        };
        match rustix::event::poll(&mut fds, Some(&timespec)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(err) => return Err(err.to_string()),
        }
        match file.read(&mut chunk) {
            Ok(0) => return Ok(bytes),
            Ok(n) if bytes.len() + n > limit => return Err(format!("the selection is over {limit} bytes")),
            Ok(n) => bytes.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.to_string()),
        }
    }
}

/// `bus-owners`' arguments: the file after `--out`, and the names.
fn bus_owners_args(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut out = None;
    let mut names = Vec::new();
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if arg == "--out" {
            out = Some(PathBuf::from(rest.next().ok_or("--out needs a file")?));
        } else {
            zbus::names::BusName::try_from(arg.as_str()).map_err(|err| format!("bad bus name {arg:?}: {err}"))?;
            names.push(arg.clone());
        }
    }
    let out = out.ok_or("bus-owners needs --out FILE")?;
    if names.is_empty() {
        return Err("bus-owners needs at least one name".into());
    }
    Ok((out, names))
}

fn bus_owners(args: &[String]) -> Result<(), String> {
    let (out, names) = bus_owners_args(args)?;
    // Only a bus the environment names: zbus's fallback would be the user's own session bus.
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .filter(|address| !address.is_empty())
        .ok_or("DBUS_SESSION_BUS_ADDRESS is not set")?;
    let owners = query_owners(&address, &names)?;
    write_owners(&out, &owners)?;
    let map: serde_json::Map<String, Value> = owners.iter().map(|(name, pid)| (name.clone(), json!(pid))).collect();
    emit(json!({ "owners": map }));
    Ok(())
}

/// The process owning each of `names` on the bus at `address` (`None`: nobody).
fn query_owners(address: &str, names: &[String]) -> Result<Vec<(String, Option<u32>)>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| format!("cannot make a tokio runtime: {err}"))?;
    runtime.block_on(async {
        let failed = |err: zbus::Error| format!("the bus at {address}: {err}");
        let connection = zbus::connection::Builder::address(address)
            .map_err(failed)?
            .build()
            .await
            .map_err(failed)?;
        let bus = zbus::fdo::DBusProxy::new(&connection).await.map_err(failed)?;
        let mut owners = Vec::with_capacity(names.len());
        for name in names {
            let bus_name = zbus::names::BusName::try_from(name.as_str()).map_err(|err| err.to_string())?;
            let pid = match bus.get_connection_unix_process_id(bus_name).await {
                Ok(pid) => Some(pid),
                Err(zbus::fdo::Error::NameHasNoOwner(_)) => None,
                Err(err) => return Err(format!("the owner of {name}: {err}")),
            };
            owners.push((name.clone(), pid));
        }
        Ok(owners)
    })
}

/// Writes `NAME PID` lines to `out` through a rename, so that a test waiting for the file never
/// reads half of it.
fn write_owners(out: &Path, owners: &[(String, Option<u32>)]) -> Result<(), String> {
    let text: String = owners
        .iter()
        .map(|(name, pid)| match pid {
            Some(pid) => format!("{name} {pid}\n"),
            None => format!("{name} none\n"),
        })
        .collect();
    write_replacing(out, text.as_bytes())
}

fn canary(args: &[String]) -> Result<(), String> {
    let [_, file] = args else {
        return Err("canary needs exactly one FILE".into());
    };
    write_replacing(Path::new(file), format!("canary {}\n", std::process::id()).as_bytes())?;
    emit(json!({ "canary": file }));
    Ok(())
}

/// Replaces `path` with `bytes` at once (a temporary file beside it, renamed).
fn write_replacing(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} is not a file", path.display()))?;
    let mut temporary = name.to_owned();
    temporary.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(temporary);
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|err| format!("cannot write {}: {err}", path.display()))
}

/// Makes the shm buffer a capture asked for, in the first format of `formats` the probe reads.
fn capture_buffer(
    state: &State,
    qh: &QueueHandle<State>,
    width: u32,
    height: u32,
    formats: &[wl_shm::Format],
) -> Result<ShmBuffer, String> {
    let readable = [
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
        wl_shm::Format::Xrgb2101010,
        wl_shm::Format::Argb2101010,
        wl_shm::Format::Xbgr2101010,
        wl_shm::Format::Abgr2101010,
    ];
    let format = readable
        .into_iter()
        .find(|f| formats.contains(f))
        .ok_or_else(|| format!("no readable shm format among {formats:?}"))?;
    let shm = state.shm.as_ref().ok_or("no wl_shm")?;
    ShmBuffer::new(shm, qh, width, height, format, &[]).map_err(|err| err.to_string())
}

/// Writes a captured buffer as a PNG and reports it.
fn save(buffer: &ShmBuffer, out: &str, y_invert: bool) -> Result<(), String> {
    let mut rgb = buffer.rgb()?;
    if y_invert {
        let row = buffer.width as usize * 3;
        let rows: Vec<Vec<u8>> = rgb.chunks_exact(row).rev().map(<[u8]>::to_vec).collect();
        rgb = rows.concat();
    }
    wl::write_png(&PathBuf::from(out), buffer.width, buffer.height, &rgb)?;
    emit(json!({ "width": buffer.width, "height": buffer.height, "path": out }));
    Ok(())
}

fn export_frame(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    let out = arg_value(args, "--out").ok_or("export-frame needs --out")?;
    state.shm = Some(bind(globals, &qh, 1..=1)?);
    let _wlr: ZwlrForeignToplevelManagerV1 = bind(globals, &qh, 3..=3)?;
    let manager: HyprlandToplevelExportManagerV1 = bind(globals, &qh, 2..=2)?;
    roundtrip(queue, state)?;
    roundtrip(queue, state)?;
    let app_id = arg_value(args, "--app-id");
    let title = arg_value(args, "--title");
    let handle = state
        .wlr_toplevels
        .iter()
        .find(|(_, t)| !t.closed && (app_id == Some(t.app_id.as_str()) || title == Some(t.title.as_str())))
        .map(|(h, _)| h.clone())
        .ok_or("no such toplevel (--app-id or --title)")?;
    let frame = manager.capture_toplevel_with_wlr_toplevel_handle(0, &handle, &qh, ());
    wait(conn, queue, state, "the frame's buffer", |s| {
        s.capture.constraints_done || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(format!("the export failed: {reason}"));
    }
    let (format, width, height, _) = state.capture.export_buffer.ok_or("no shm buffer was offered")?;
    let buffer = capture_buffer(state, &qh, width, height, &[format])?;
    frame.copy(&buffer.buffer, 1);
    wait(conn, queue, state, "the frame", |s| {
        s.capture.ready || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(format!("the export failed: {reason}"));
    }
    save(&buffer, out, state.capture.y_invert)
}

fn capture_output(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    let out = arg_value(args, "--out").ok_or("capture-output needs --out")?;
    let name = arg_value(args, "--output").ok_or("capture-output needs --output")?;
    let output = state
        .outputs
        .iter()
        .find(|(_, n)| n == name)
        .map(|(o, _)| o.clone())
        .ok_or_else(|| format!("no output {name}"))?;
    state.shm = Some(bind(globals, &qh, 1..=1)?);
    let sources: ExtOutputImageCaptureSourceManagerV1 = bind(globals, &qh, 1..=1)?;
    let manager: ExtImageCopyCaptureManagerV1 = bind(globals, &qh, 1..=1)?;
    let source = sources.create_source(&output, &qh, ());
    let options = if wl::has_flag(args, "--cursor") {
        Options::PaintCursors
    } else {
        Options::empty()
    };
    let session = manager.create_session(&source, options, &qh, ());
    wait(conn, queue, state, "the session's constraints", |s| {
        s.capture.constraints_done || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(reason.clone());
    }
    let (width, height) = state.capture.size.ok_or("no buffer size")?;
    let buffer = capture_buffer(state, &qh, width, height, &state.capture.shm_formats.clone())?;
    let frame = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer.buffer);
    frame.damage_buffer(0, 0, width as i32, height as i32);
    frame.capture();
    wait(conn, queue, state, "the frame", |s| {
        s.capture.ready || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(format!("the capture failed: {reason}"));
    }
    save(&buffer, out, false)
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            if let Some((_, known)) = state.outputs.iter_mut().find(|(o, _)| o == output) {
                *known = name;
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.ext_toplevels.push((toplevel, ExtToplevel::default()));
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, toplevel)) = state.ext_toplevels.iter_mut().find(|(h, _)| h == handle) else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => toplevel.identifier = identifier,
            ext_foreign_toplevel_handle_v1::Event::Title { title } => toplevel.title = title,
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => toplevel.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Done => toplevel.done = true,
            ext_foreign_toplevel_handle_v1::Event::Closed => toplevel.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.wlr_toplevels.push((toplevel, WlrToplevel::default()));
        }
    }

    event_created_child!(State, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, toplevel)) = state.wlr_toplevels.iter_mut().find(|(h, _)| h == handle) else {
            return;
        };
        match event {
            zwlr_foreign_toplevel_handle_v1::Event::Title { title } => toplevel.title = title,
            zwlr_foreign_toplevel_handle_v1::Event::AppId { app_id } => toplevel.app_id = app_id,
            zwlr_foreign_toplevel_handle_v1::Event::OutputEnter { output } => toplevel.outputs.push(output),
            zwlr_foreign_toplevel_handle_v1::Event::OutputLeave { output } => toplevel.outputs.retain(|o| *o != output),
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
                toplevel.states = state
                    .chunks_exact(4)
                    .filter_map(|b| match u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) {
                        0 => Some("maximized"),
                        1 => Some("minimized"),
                        2 => Some("activated"),
                        3 => Some("fullscreen"),
                        _ => None,
                    })
                    .collect();
            }
            zwlr_foreign_toplevel_handle_v1::Event::Done => toplevel.done = true,
            zwlr_foreign_toplevel_handle_v1::Event::Closed => toplevel.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_workspace_manager_v1::Event::WorkspaceGroup { workspace_group } => {
                state.groups.push((workspace_group, Group::default()));
            }
            ext_workspace_manager_v1::Event::Workspace { workspace } => {
                state.workspaces.push((workspace, Workspace::default()));
            }
            ext_workspace_manager_v1::Event::Done => state.workspaces_done += 1,
            _ => {}
        }
    }

    event_created_child!(State, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtWorkspaceGroupHandleV1,
        event: ext_workspace_group_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, group)) = state.groups.iter_mut().find(|(h, _)| h == handle) else {
            return;
        };
        match event {
            ext_workspace_group_handle_v1::Event::OutputEnter { output } => group.outputs.push(output),
            ext_workspace_group_handle_v1::Event::OutputLeave { output } => group.outputs.retain(|o| *o != output),
            ext_workspace_group_handle_v1::Event::WorkspaceEnter { workspace } => group.workspaces.push(workspace),
            ext_workspace_group_handle_v1::Event::WorkspaceLeave { workspace } => {
                group.workspaces.retain(|w| *w != workspace)
            }
            ext_workspace_group_handle_v1::Event::Removed => group.removed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, workspace)) = state.workspaces.iter_mut().find(|(h, _)| h == handle) else {
            return;
        };
        match event {
            ext_workspace_handle_v1::Event::Id { id } => workspace.id = Some(id),
            ext_workspace_handle_v1::Event::Name { name } => workspace.name = name,
            ext_workspace_handle_v1::Event::Coordinates { coordinates } => {
                workspace.coordinates = coordinates
                    .chunks_exact(4)
                    .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
            }
            ext_workspace_handle_v1::Event::State { state } => {
                workspace.state = match state {
                    WEnum::Value(state) => state.bits(),
                    WEnum::Unknown(bits) => bits,
                };
            }
            ext_workspace_handle_v1::Event::Removed => workspace.removed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.locked = true,
            ext_session_lock_v1::Event::Finished => state.lock_finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        lock_surface: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure { serial, width, height } = event {
            lock_surface.ack_configure(serial);
            let colour = state.lock_colour.map(u16::from);
            let Some(shm) = state.shm.clone() else { return };
            let Some(entry) = state.lock_surfaces.iter_mut().find(|(s, _, _)| s == lock_surface) else {
                return;
            };
            let (width, height) = (width.max(1), height.max(1));
            let pixels = wl::solid(wl_shm::Format::Xrgb8888, width, height, colour);
            match ShmBuffer::new(&shm, qh, width, height, wl_shm::Format::Xrgb8888, &pixels) {
                Ok(buffer) => {
                    entry.1.attach(Some(&buffer.buffer), 0, 0);
                    entry.1.damage_buffer(0, 0, width as i32, height as i32);
                    entry.1.commit();
                    entry.2 = Some(buffer);
                }
                Err(err) => eprintln!("e2e-probe: cannot make a lock buffer: {err}"),
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                layer.ack_configure(serial);
                let (Some(shm), Some(surface)) = (state.shm.clone(), state.layer_surface.clone()) else {
                    return;
                };
                let (width, height) = (width.max(1), height.max(1));
                let pixels = wl::tinted(width, height, state.lock_colour, state.layer_split, state.layer_alpha);
                match ShmBuffer::new(&shm, qh, width, height, wl::tinted_format(state.layer_alpha), &pixels) {
                    Ok(buffer) => {
                        surface.attach(Some(&buffer.buffer), 0, 0);
                        surface.damage_buffer(0, 0, width as i32, height as i32);
                        surface.commit();
                        state.layer_buffer = Some(buffer);
                        emit(json!({ "event": "configured", "width": width, "height": height }));
                    }
                    Err(err) => eprintln!("e2e-probe: cannot make a layer buffer: {err}"),
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.layer_closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: ext_background_effect_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities { flags } = event {
            emit(wl::capabilities_json(flags.into()));
        }
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => emit(json!({ "event": "idled" })),
            ext_idle_notification_v1::Event::Resumed => emit(json!({ "event": "resumed" })),
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                state.capture.size = Some((width, height));
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat {
                format: WEnum::Value(format),
            } => state.capture.shm_formats.push(format),
            ext_image_copy_capture_session_v1::Event::Done => state.capture.constraints_done = true,
            ext_image_copy_capture_session_v1::Event::Stopped => {
                state.capture.failed = Some("the session stopped".into());
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Ready => state.capture.ready = true,
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                state.capture.failed = Some(format!("failed: {reason:?}"));
            }
            _ => {}
        }
    }
}

/// The heads wlr-output-management lists (`{"serial", "heads": [{name, enabled, modes, mode,
/// position, scale}]}`); with `--output`, a configuration for that head is then applied
/// (`--test`: tested), its answer printed (`{"result": …}`) and, once the compositor told what
/// changed, the heads again.
fn output_management(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    let manager: ZwlrOutputManagerV1 = bind(globals, &qh, 4..=4)?;
    wait(conn, queue, state, "the heads", |s| !s.management.done.is_empty())?;
    emit(state.management.json());
    let Some(name) = arg_value(args, "--output") else {
        return Ok(());
    };
    let serial = *state.management.done.last().ok_or("no serial")?;
    let (head, modes) = state
        .management
        .heads
        .iter()
        .find(|(_, head)| head.name == name && !head.finished)
        .map(|(object, head)| (object.clone(), head.modes.clone()))
        .ok_or_else(|| format!("no head {name}"))?;
    let configuration = manager.create_configuration(serial, &qh, ());
    if wl::has_flag(args, "--off") {
        configuration.disable_head(&head);
    } else {
        let wanted = configuration.enable_head(&head, &qh, ());
        if let Some(text) = arg_value(args, "--scale") {
            wanted.set_scale(text.parse().map_err(|_| format!("--scale {text}: not a number"))?);
        }
        if let Some(text) = arg_value(args, "--position") {
            let numbers: Vec<i32> = text.split(',').filter_map(|part| part.trim().parse().ok()).collect();
            let [x, y] = <[i32; 2]>::try_from(numbers).map_err(|_| format!("--position {text}: not X,Y"))?;
            wanted.set_position(x, y);
        }
        if let Some(text) = arg_value(args, "--mode") {
            let numbers: Vec<i32> = text.split(['x', '@']).filter_map(|part| part.trim().parse().ok()).collect();
            let numbers = <[i32; 3]>::try_from(numbers).map_err(|_| format!("--mode {text}: not WxH@MHZ"))?;
            let mode = modes
                .iter()
                .find(|mode| state.management.mode(mode) == numbers)
                .ok_or_else(|| format!("{name} has no mode {text}"))?;
            wanted.set_mode(mode);
        }
    }
    let told = state.management.done.len();
    let test = wl::has_flag(args, "--test");
    if test {
        configuration.test();
    } else {
        configuration.apply();
    }
    wait(conn, queue, state, "the configuration's answer", |s| s.management.result.is_some())?;
    let result = state.management.result.unwrap_or("?");
    emit(json!({ "result": result }));
    if result == "succeeded" && !test {
        wait(conn, queue, state, "what changed", |s| s.management.done.len() > told)?;
        emit(state.management.json());
    }
    configuration.destroy();
    Ok(())
}

impl Dispatch<ZwlrOutputManagerV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => state.management.heads.push((head, ManagedHead::default())),
            zwlr_output_manager_v1::Event::Done { serial } => state.management.done.push(serial),
            _ => {}
        }
    }

    event_created_child!(State, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for State {
    fn event(
        state: &mut Self,
        head: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, entry)) = state.management.heads.iter_mut().find(|(known, _)| known == head) else {
            return;
        };
        match event {
            zwlr_output_head_v1::Event::Name { name } => entry.name = name,
            zwlr_output_head_v1::Event::Mode { mode } => entry.modes.push(mode),
            zwlr_output_head_v1::Event::Enabled { enabled } => entry.enabled = enabled != 0,
            zwlr_output_head_v1::Event::CurrentMode { mode } => entry.current_mode = Some(mode),
            zwlr_output_head_v1::Event::Position { x, y } => entry.position = Some((x, y)),
            zwlr_output_head_v1::Event::Scale { scale } => entry.scale = Some(scale),
            zwlr_output_head_v1::Event::Finished => entry.finished = true,
            _ => {}
        }
    }

    event_created_child!(State, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for State {
    fn event(
        state: &mut Self,
        mode: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let modes = &mut state.management.modes;
        if !modes.iter().any(|(known, _)| known == mode) {
            modes.push((mode.clone(), [0; 3]));
        }
        let Some((_, numbers)) = modes.iter_mut().find(|(known, _)| known == mode) else {
            return;
        };
        match event {
            zwlr_output_mode_v1::Event::Size { width, height } => (numbers[0], numbers[1]) = (width, height),
            zwlr_output_mode_v1::Event::Refresh { refresh } => numbers[2] = refresh,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.management.result = Some(match event {
            zwlr_output_configuration_v1::Event::Succeeded => "succeeded",
            zwlr_output_configuration_v1::Event::Failed => "failed",
            zwlr_output_configuration_v1::Event::Cancelled => "cancelled",
            _ => "?",
        });
    }
}

delegate_noop!(State: ignore ZwlrOutputConfigurationHeadV1);

/// One wlr-screencopy frame of an output, or of `--region` of it (its logical coordinates), as
/// a client of `--version` (3 unless given) gets it: the picture is written as it came, which
/// for a turned output is as the monitor is wired. `--damage` asks with `copy_with_damage`,
/// which waits for the output to show something new.
fn screencopy(
    args: &[String],
    conn: &Connection,
    globals: &GlobalList,
    queue: &mut Queue,
    state: &mut State,
) -> Result<(), String> {
    let qh = queue.handle();
    let out = arg_value(args, "--out").ok_or("screencopy needs --out")?;
    let name = arg_value(args, "--output").ok_or("screencopy needs --output")?;
    let version: u32 = arg_value(args, "--version")
        .map(|text| text.parse().map_err(|_| format!("--version {text}: not a number")))
        .transpose()?
        .unwrap_or(3);
    let region = arg_value(args, "--region")
        .map(|text| {
            let numbers: Vec<i32> = text.split(',').filter_map(|part| part.trim().parse().ok()).collect();
            <[i32; 4]>::try_from(numbers).map_err(|_| format!("--region {text}: not X,Y,W,H"))
        })
        .transpose()?;
    let with_damage = wl::has_flag(args, "--damage");
    if with_damage && version < 2 {
        return Err("--damage needs --version 2 or newer".into());
    }
    let output = state
        .outputs
        .iter()
        .find(|(_, n)| n == name)
        .map(|(o, _)| o.clone())
        .ok_or_else(|| format!("no output {name}"))?;
    state.shm = Some(bind(globals, &qh, 1..=1)?);
    let manager: ZwlrScreencopyManagerV1 = bind(globals, &qh, version..=version)?;
    let cursor = i32::from(wl::has_flag(args, "--cursor"));
    let frame = match region {
        Some([x, y, width, height]) => manager.capture_output_region(cursor, &output, x, y, width, height, &qh, ()),
        None => manager.capture_output(cursor, &output, &qh, ()),
    };
    wait(conn, queue, state, "the frame's buffer", |s| {
        s.capture.constraints_done || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(format!("the screencopy failed: {reason}"));
    }
    let (format, width, height, stride) = state.capture.export_buffer.ok_or("no shm buffer was offered")?;
    if stride != width * 4 {
        return Err(format!("a stride of {stride} for a width of {width}"));
    }
    let buffer = capture_buffer(state, &qh, width, height, &[format])?;
    if with_damage {
        frame.copy_with_damage(&buffer.buffer);
    } else {
        frame.copy(&buffer.buffer);
    }
    wait(conn, queue, state, "the frame", |s| {
        s.capture.ready || s.capture.failed.is_some()
    })?;
    if let Some(reason) = &state.capture.failed {
        return Err(format!("the screencopy failed: {reason}"));
    }
    emit(json!({ "dmabuf": state.capture.dmabuf_offered, "damage": state.capture.damage }));
    save(&buffer, out, state.capture.y_invert)
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => {
                state.capture.export_buffer = Some((format, width, height, stride));
                // Before version 3 nothing follows: `buffer` is all a frame is told.
                state.capture.constraints_done |= frame.version() < 3;
            }
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf { .. } => state.capture.dmabuf_offered = true,
            zwlr_screencopy_frame_v1::Event::BufferDone => state.capture.constraints_done = true,
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                state.capture.y_invert =
                    matches!(flags, WEnum::Value(f) if f.contains(zwlr_screencopy_frame_v1::Flags::YInvert));
            }
            zwlr_screencopy_frame_v1::Event::Damage { x, y, width, height } => {
                state.capture.damage.push([x, y, width, height]);
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => state.capture.ready = true,
            zwlr_screencopy_frame_v1::Event::Failed => state.capture.failed = Some("failed".into()),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZwlrScreencopyManagerV1);

impl Dispatch<HyprlandToplevelExportFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &HyprlandToplevelExportFrameV1,
        event: hyprland_toplevel_export_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            hyprland_toplevel_export_frame_v1::Event::Buffer {
                format: WEnum::Value(format),
                width,
                height,
                stride,
            } => state.capture.export_buffer = Some((format, width, height, stride)),
            hyprland_toplevel_export_frame_v1::Event::BufferDone => state.capture.constraints_done = true,
            hyprland_toplevel_export_frame_v1::Event::Flags { flags } => {
                state.capture.y_invert =
                    matches!(flags, WEnum::Value(f) if f.contains(hyprland_toplevel_export_frame_v1::Flags::YInvert));
            }
            hyprland_toplevel_export_frame_v1::Event::Ready { .. } => state.capture.ready = true,
            hyprland_toplevel_export_frame_v1::Event::Failed => state.capture.failed = Some("failed".into()),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ExtBackgroundEffectSurfaceV1);
delegate_noop!(State: ignore OrgKdeKwinBlurManager);
delegate_noop!(State: ignore OrgKdeKwinBlur);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlSeat);

impl Dispatch<WlKeyboard, ()> for State {
    fn event(_: &mut Self, _: &WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_keyboard::Event::Key { key, state, .. } = event {
            let state = match state {
                WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                _ => "released",
            };
            emit(json!({ "event": "key", "key": key, "state": state }));
        }
    }
}
delegate_noop!(State: ignore ExtSessionLockManagerV1);
delegate_noop!(State: ignore ExtIdleNotifierV1);
delegate_noop!(State: ignore ExtImageCaptureSourceV1);
delegate_noop!(State: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(State: ignore HyprlandToplevelExportManagerV1);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore ZwlrDataControlManagerV1);

impl Dispatch<ZwlrDataControlDeviceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let clipboard = &mut state.clipboard;
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => clipboard.offers.push((id, Vec::new())),
            zwlr_data_control_device_v1::Event::Selection { id } => {
                // The offer that was the clipboard before is done with.
                if let Some(Some(old)) = clipboard.selection.take() {
                    if id.as_ref() != Some(&old) {
                        old.destroy();
                        clipboard.offers.retain(|(offer, _)| *offer != old);
                    }
                }
                clipboard.selection = Some(id);
            }
            zwlr_data_control_device_v1::Event::Finished => clipboard.finished = true,
            // The primary selection's offers are not kept.
            zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                offer.destroy();
                clipboard.offers.retain(|(o, _)| *o != offer);
            }
            _ => {}
        }
    }

    event_created_child!(State, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for State {
    fn event(
        state: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            if let Some((_, mimes)) = state.clipboard.offers.iter_mut().find(|(o, _)| o == offer) {
                mimes.push(mime_type);
            }
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                let content = state
                    .clipboard
                    .served
                    .iter()
                    .find(|(mime, _)| *mime == mime_type)
                    .map(|(_, content)| content.clone());
                emit(json!({ "event": "sent", "mime": mime_type }));
                // Written on a thread of its own: a reader that drains slowly must not hold up
                // the connection, and the fd closes (the reader's end of file) when it is done.
                if let Some(content) = content {
                    std::thread::spawn(move || {
                        use std::io::Write;
                        let _ = std::fs::File::from(fd).write_all(&content);
                    });
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => state.clipboard.cancelled = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skarn_e2e::services::FakeService;
    use skarn_e2e::{Rgb, Session, SessionBuilder, Skip, gate, probes, scenario};

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    /// Each `--mime` takes the `--data` or `--file` after it; anything out of order is refused
    /// rather than guessed at.
    #[test]
    fn clip_set_pairs_types_with_their_content() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("x.png");
        std::fs::write(&png, [0x89, b'P', b'N', b'G']).unwrap();
        let png = png.to_str().unwrap();
        let parsed = clip_set_args(&args(&[
            "clip-set",
            "--mime",
            "text/plain",
            "--data",
            "alpha",
            "--mime",
            "image/png",
            "--file",
            png,
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            [
                ("text/plain".to_owned(), b"alpha".to_vec()),
                ("image/png".to_owned(), vec![0x89, b'P', b'N', b'G']),
            ]
        );
        let empty = clip_set_args(&args(&["clip-set", "--mime", "text/plain", "--data", ""])).unwrap();
        assert_eq!(empty, [("text/plain".to_owned(), Vec::new())]);
        for bad in [
            &["clip-set"][..],
            &["clip-set", "--data", "alpha"],
            &["clip-set", "--mime", "text/plain"],
            &["clip-set", "--mime", "text/plain", "--data", "a", "--data", "b"],
            &[
                "clip-set", "--mime", "a/b", "--data", "a", "--mime", "a/b", "--data", "b",
            ],
            &["clip-set", "--mime", "text/plain", "--data"],
            &["clip-set", "--mime", "text/plain", "--file", "/nonexistent/skarn-e2e"],
            &["clip-set", "--mime", "text/plain", "--data", "a", "alpha"],
        ] {
            assert!(clip_set_args(&args(bad)).is_err(), "{bad:?} was taken");
        }
    }

    /// Without `--mime`, a text type is read before anything else, the UTF-8 one first.
    #[test]
    fn clip_get_prefers_text() {
        let offered = args(&["image/png", "text/plain", "text/plain;charset=utf-8"]);
        assert_eq!(clip_type(&offered, None), Ok("text/plain;charset=utf-8"));
        assert_eq!(clip_type(&offered, Some("image/png")), Ok("image/png"));
        assert!(clip_type(&offered, Some("text/html")).is_err());
        assert_eq!(clip_type(&args(&["image/png", "UTF8_STRING"]), None), Ok("UTF8_STRING"));
        assert_eq!(clip_type(&args(&["image/png"]), None), Ok("image/png"));
        assert!(clip_type(&[], None).is_err());
    }

    #[test]
    fn bus_owners_takes_a_file_and_names() {
        let (out, names) = bus_owners_args(&args(&[
            "bus-owners",
            "--out",
            "/tmp/x",
            "org.freedesktop.Notifications",
            "org.kde.StatusNotifierWatcher",
        ]))
        .unwrap();
        assert_eq!(out, Path::new("/tmp/x"));
        assert_eq!(
            names,
            ["org.freedesktop.Notifications", "org.kde.StatusNotifierWatcher"]
        );
        for bad in [
            &["bus-owners", "org.a.B"][..],
            &["bus-owners", "--out", "/tmp/x"],
            &["bus-owners", "--out"],
            &["bus-owners", "--out", "/tmp/x", "not a name"],
        ] {
            assert!(bus_owners_args(&args(bad)).is_err(), "{bad:?} was taken");
        }
    }

    /// On a private bus: a name this process owns names this process, a name nobody owns says
    /// so, and the file holds both lines.
    #[test]
    fn bus_owners_names_each_owner() {
        let Ok(bus) = skarn_testkit::PrivateBus::session() else {
            return;
        };
        let _notifications = FakeService::notifications(bus.address());
        let names = args(&["org.freedesktop.Notifications", "org.skarn.E2e.Nobody"]);
        let owners = query_owners(bus.address(), &names).unwrap();
        assert_eq!(
            owners,
            [
                ("org.freedesktop.Notifications".to_owned(), Some(std::process::id())),
                ("org.skarn.E2e.Nobody".to_owned(), None),
            ]
        );
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("owners");
        write_owners(&out, &owners).unwrap();
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!(
                "org.freedesktop.Notifications {}\norg.skarn.E2e.Nobody none\n",
                std::process::id()
            )
        );
        // Nothing but the file is left beside it.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn canary_writes_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canary");
        let file_text = file.to_str().unwrap();
        canary(&args(&["canary", file_text])).unwrap();
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("canary {}\n", std::process::id())
        );
        assert!(canary(&args(&["canary"])).is_err());
        assert!(canary(&args(&["canary", file_text, "more"])).is_err());
    }

    /// What `clip-get` prints, failing the test when it fails.
    fn clip_get_json(s: &Session, extra: &[&str]) -> Value {
        let mut argv = vec!["clip-get"];
        argv.extend_from_slice(extra);
        probes::run(s, &argv, skarn_e2e::PATIENCE)
            .pop()
            .expect("clip-get printed nothing")
    }

    scenario! {
        /// The clipboard through the real compositor: `clip-set` owns it with two types and
        /// serves each read, `clip-get` reads the text by default and the image when asked, and a
        /// second `clip-set` replaces the first, which then exits.
        fn clip_set_and_get_round_trip() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().start()?;
            s.require_ipc()?;
            let empty = clip_get_json(&s, &[]);
            assert_eq!(empty["mime"], Value::Null, "{empty}");

            let cover = skarn_e2e::dirs::fixtures().join("art/cover.png");
            let cover_bytes = std::fs::read(&cover).unwrap();
            let mut first = probes::spawn(
                &s,
                &[
                    "clip-set",
                    "--mime",
                    "text/plain;charset=utf-8",
                    "--data",
                    "alpha",
                    "--mime",
                    "image/png",
                    "--file",
                    cover.to_str().unwrap(),
                ],
            );
            first.wait_json(|line| line["event"] == "set");
            let text = clip_get_json(&s, &[]);
            assert_eq!(text["text"], "alpha", "{text}");
            assert_eq!(text["mimes"], json!(["text/plain;charset=utf-8", "image/png"]));
            let out = s.dirs().path().join("clip.png");
            let image = clip_get_json(&s, &["--mime", "image/png", "--out", out.to_str().unwrap()]);
            assert_eq!(image["bytes"], cover_bytes.len(), "{image}");
            assert_eq!(std::fs::read(&out).unwrap(), cover_bytes);
            first.wait_json(|line| line["event"] == "sent" && line["mime"] == "image/png");

            let _second = probes::spawn(&s, &["clip-set", "--mime", "text/plain", "--data", "beta"]);
            first.wait_json(|line| line["event"] == "cancelled");
            assert!(first.wait_exit(skarn_e2e::PATIENCE).is_some_and(|status| status.success()));
            assert_eq!(clip_get_json(&s, &[])["text"], "beta");
            Ok(())
        }
    }

    scenario! {
        /// The effect requests of EFX.3 against whatever the compositor offers: a `--split` layer
        /// paints its halves, and `--bg-effect` and the `bg-effect` and `kde-blur` commands answer
        /// `set` or (a compositor without the protocol) `unsupported`, never an error.
        fn effect_requests_report_what_the_compositor_did() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().start()?;
            let status = |line: &Value| line["status"].as_str().map(str::to_owned);
            let settled = |line: &Value| matches!(status(line).as_deref(), Some("set" | "unsupported"));

            let wall = probes::spawn(
                &s,
                &[
                    "layer", "--output", "HEADLESS-1", "--background", "--fill", "--namespace", "wall-probe",
                    "--split", "ff0000", "0000ff", "--bg-effect", "0,0,10,10",
                ],
            );
            let asked = wall.wait_json(|line| line["event"] == "bg-effect");
            assert!(settled(&asked), "{asked}");
            wall.wait_json(|line| line["event"] == "configured");
            s.wait_idle();
            let shot = s.readback("HEADLESS-1", None);
            let (left, right) = (shot.pixel(40, shot.height / 2), shot.pixel(shot.width - 40, shot.height / 2));
            assert!(left.near(Rgb(255, 0, 0), 2) && right.near(Rgb(0, 0, 255), 2), "{left:?} {right:?}");

            let mut window = s.solid_window_with(
                "effects-probe",
                [0, 255, 0],
                &["--alpha", "0.5", "--bg-effect", "0,0,20,20;30,0,10,10", "--kde-blur"],
            );
            let ext = window.wait_json(|line| line["event"] == "bg-effect");
            assert!(settled(&ext), "{ext}");
            let kde = window.wait_json(|line| line["event"] == "kde-blur");
            assert!(settled(&kde), "{kde}");
            window.wait_json(|line| line["event"] == "configure");
            for (command, event) in [
                ("bg-effect null", "bg-effect"),
                ("bg-effect 1,2,3,4", "bg-effect"),
                ("kde-blur 5,6,7,8", "kde-blur"),
                ("kde-blur off", "kde-blur"),
            ] {
                window.send_line(command);
                let line = window.wait_json(|line| line["event"] == event);
                assert!(line["status"].is_string(), "{command}: {line}");
            }
            window.send_line("alpha 0.25");
            let alpha = window.wait_json(|line| line["event"] == "alpha");
            assert_eq!(alpha["byte"], 64, "{alpha}");
            Ok(())
        }
    }

    scenario! {
        /// Skarn implements both client protocols (EFX.5): the probes see `set`, not `unsupported`, and
        /// the manager advertises `blur`.
        fn skarn_accepts_the_client_blur_requests() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().start()?;
            let wall = probes::spawn(
                &s,
                &[
                    "layer", "--output", "HEADLESS-1", "--background", "--fill", "--namespace", "wall-probe",
                    "--split", "ff0000", "0000ff", "--bg-effect", "0,0,10,10",
                ],
            );
            let caps = wall.wait_json(|line| line["event"] == "bg-effect-capabilities");
            assert_eq!(caps["blur"], true, "{caps}");
            let asked = wall.wait_json(|line| line["event"] == "bg-effect");
            assert_eq!(asked["status"], "set", "{asked}");
            wall.wait_json(|line| line["event"] == "configured");

            let mut window = s.solid_window_with(
                "effects-probe",
                [0, 255, 0],
                &["--alpha", "0.5", "--bg-effect", "0,0,20,20;30,0,10,10", "--kde-blur"],
            );
            let ext = window.wait_json(|line| line["event"] == "bg-effect");
            assert_eq!(ext["status"], "set", "{ext}");
            let kde = window.wait_json(|line| line["event"] == "kde-blur");
            assert_eq!(kde["status"], "set", "{kde}");
            window.wait_json(|line| line["event"] == "configure");
            // The window's output is cumulative: each answer is told by its status (and regions).
            for (command, event, status, regions) in [
                ("bg-effect null", "bg-effect", "removed", Value::Null),
                ("bg-effect 1,2,3,4", "bg-effect", "set", json!([[1, 2, 3, 4]])),
                ("bg-effect destroy", "bg-effect", "destroyed", Value::Null),
                ("kde-blur off", "kde-blur", "unset", Value::Null),
            ] {
                window.send_line(command);
                window.wait_json(|line| {
                    line["event"] == event
                        && line["status"] == status
                        && (regions.is_null() || line["regions"] == regions)
                });
            }
            Ok(())
        }
    }
}
