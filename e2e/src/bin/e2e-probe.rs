//! `e2e-probe`: protocol probes for the end-to-end tests (04 §4.5), each printing JSON lines.
//!
//! ```text
//! e2e-probe outputs                                     the wl_output globals: their names
//! e2e-probe layer --output NAME [--namespace NS] [--height N] [--colour RRGGBB]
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
//! ```
//!
//! The one-shot commands print what they found and exit 0; a failure prints `{"error": …}` and
//! exits 1. `lock` prints `{"event":"locked"}` once the compositor confirms the lock (its lock
//! surfaces, one an output, painted in `--colour`), then holds the lock until a line `unlock` on
//! stdin: a probe killed while it holds the lock leaves the session locked, as a crashed locker
//! must; meanwhile it prints the keys its lock surfaces get (`{"event":"key","key":N,"state":
//! "pressed"|"released"}`, evdev codes). `layer` prints `{"event":"configured",…}` and `{"event":"closed"}` (then exits 0) when
//! the compositor closes it, as it does when its output goes. `idle` prints `{"event":"idled"}`
//! and `{"event":"resumed"}` until it is killed.

use std::path::PathBuf;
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
    wl_output::WlOutput, wl_registry::WlRegistry, wl_seat::WlSeat, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child};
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
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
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
    layer_closed: bool,
    shm: Option<WlShm>,
    capture: Capture,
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
    let layer = shell.get_layer_surface(
        &surface,
        Some(&output),
        zwlr_layer_shell_v1::Layer::Top,
        namespace.into(),
        &qh,
        (),
    );
    layer.set_size(0, height);
    layer.set_anchor(Anchor::Bottom | Anchor::Left | Anchor::Right);
    layer.set_exclusive_zone(height as i32);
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
                let pixels = wl::solid(
                    wl_shm::Format::Xrgb8888,
                    width,
                    height,
                    state.lock_colour.map(u16::from),
                );
                match ShmBuffer::new(&shm, qh, width, height, wl_shm::Format::Xrgb8888, &pixels) {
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
