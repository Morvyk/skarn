//! `skarn msg`'s output for people (02 §17.5). Stable only in spirit: scripts use `--json`.

use std::fmt::Write as _;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::action::{Action, ActionReply};
use crate::event::{ClipboardChange, Event};
use crate::model::{
    Bind, CaptureSession, CaptureTarget, ClipboardEntry, ClipboardKind, ConfigInfo, Cursor, Effects, Focus, InputDevice, Keyboard, Layer, Output,
    Peer, Permissions, ScreenshotInfo, SessionState, Version, Window, Workspace,
};
use crate::request::{
    BatchReply, BatchResult, BindReply, BindsReply, CaptureSessionsReply, ClipboardEntryReply, ClipboardHistoryReply,
    ConfigGetReply, ConfigReply, CursorReply,
    FocusReply, InputDevicesReply, KeyboardReply, LayersReply, MaybeOutputReply, MaybeWindowReply, MaybeWorkspaceReply,
    OutputReply, OutputsReply, PickColorReply, Request, ScreenshotReply, SessionReply, SyncReply, WindowAtReply,
    WindowIconReply, WindowReply, WindowsReply, WorkspaceReply, WorkspacesReply,
};

/// The text for a request's reply (`ok` as it came), without a trailing newline; empty when there
/// is nothing to say. A reply that does not have the expected shape is an error message.
pub fn reply(request: &Request, ok: Value) -> Result<String, String> {
    Ok(match request {
        Request::Hello(_) | Request::Unsubscribe(_) | Request::Subscribe(_) | Request::UnregisterBind(_) => {
            String::new()
        }
        Request::Version(_) => version(&parse(ok)?),
        Request::Permissions(_) => permissions(&parse(ok)?),
        Request::Sync(_) => {
            let SyncReply { seq, time_ms } = parse(ok)?;
            format!("Synced at event {seq} ({time_ms} ms)")
        }
        Request::Action(action) => action_reply(action, &parse(ok)?),
        Request::Batch(batch) => {
            let BatchReply { results } = parse(ok)?;
            let mut lines = Vec::new();
            for (action, result) in batch.actions.iter().zip(&results) {
                lines.push(match result {
                    BatchResult::Ok(reply) => action_reply(action, reply),
                    BatchResult::Error(error) => format!("{}: error: {error}", action.name()),
                });
            }
            for action in batch.actions.iter().skip(results.len()) {
                lines.push(format!("{}: not run", action.name()));
            }
            lines.join("\n")
        }
        Request::Windows(_) => {
            let WindowsReply { windows } = parse(ok)?;
            if windows.is_empty() {
                "No windows".into()
            } else {
                windows.iter().map(window).collect::<Vec<_>>().join("\n\n")
            }
        }
        Request::Window(_) => window(&parse::<WindowReply>(ok)?.window),
        Request::FocusedWindow(_) => match parse::<MaybeWindowReply>(ok)?.window {
            Some(focused) => window(&focused),
            None => "No focused window".into(),
        },
        Request::PickWindow(_) => match parse::<MaybeWindowReply>(ok)?.window {
            Some(picked) => window(&picked),
            None => "Cancelled".into(),
        },
        Request::WindowAt(_) => {
            let WindowAtReply {
                window: found,
                layer: found_layer,
                over,
            } = parse(ok)?;
            let mut text = format!("Over: {}", word(&over));
            if let Some(found) = found {
                write!(text, "\n{}", window(&found)).unwrap();
            }
            if let Some(found) = found_layer {
                write!(text, "\n{}", layer(&found)).unwrap();
            }
            text
        }
        Request::WindowIcon(_) => parse::<WindowIconReply>(ok)?.path.unwrap_or_else(|| "No icon".into()),
        Request::Workspaces(_) => {
            let WorkspacesReply { workspaces } = parse(ok)?;
            if workspaces.is_empty() {
                "No workspaces".into()
            } else {
                workspaces.iter().map(workspace).collect::<Vec<_>>().join("\n")
            }
        }
        Request::Workspace(_) => workspace(&parse::<WorkspaceReply>(ok)?.workspace),
        Request::FocusedWorkspace(_) => match parse::<MaybeWorkspaceReply>(ok)?.workspace {
            Some(focused) => workspace(&focused),
            None => "No focused workspace".into(),
        },
        Request::Outputs(_) => {
            let OutputsReply { outputs } = parse(ok)?;
            if outputs.is_empty() {
                "No outputs".into()
            } else {
                outputs.iter().map(output).collect::<Vec<_>>().join("\n\n")
            }
        }
        Request::Output(_) => output(&parse::<OutputReply>(ok)?.output),
        Request::FocusedOutput(_) => match parse::<MaybeOutputReply>(ok)?.output {
            Some(focused) => output(&focused),
            None => "No focused output".into(),
        },
        Request::Focus(_) => focus(&parse::<FocusReply>(ok)?.focus),
        Request::Layers(_) => {
            let LayersReply { layers } = parse(ok)?;
            if layers.is_empty() {
                "No layer surfaces".into()
            } else {
                layers.iter().map(layer).collect::<Vec<_>>().join("\n")
            }
        }
        Request::Keyboard(_) => keyboard(&parse::<KeyboardReply>(ok)?.keyboard),
        Request::InputDevices(_) => {
            let InputDevicesReply { devices } = parse(ok)?;
            if devices.is_empty() {
                "No input devices".into()
            } else {
                devices.iter().map(device).collect::<Vec<_>>().join("\n")
            }
        }
        Request::Cursor(_) => cursor(&parse::<CursorReply>(ok)?.cursor),
        Request::Binds(_) => {
            let BindsReply { binds } = parse(ok)?;
            if binds.is_empty() {
                "No binds".into()
            } else {
                binds.iter().map(bind).collect::<Vec<_>>().join("\n")
            }
        }
        Request::Config(_) => config(&parse::<ConfigReply>(ok)?.config),
        Request::ConfigGet(_) => {
            let ConfigGetReply { value } = parse(ok)?;
            match value {
                Value::String(text) => text,
                other => serde_json::to_string_pretty(&other).unwrap_or_default(),
            }
        }
        Request::CaptureSessions(_) => {
            let CaptureSessionsReply { sessions } = parse(ok)?;
            if sessions.is_empty() {
                "No captures".into()
            } else {
                sessions.iter().map(capture).collect::<Vec<_>>().join("\n")
            }
        }
        Request::Session(_) => session(&parse::<SessionReply>(ok)?.session),
        Request::Screenshot(params) => {
            let ScreenshotReply { screenshot } = parse(ok)?;
            // With `-o -` the image went to stdout; nothing else may.
            if params.fd {
                String::new()
            } else {
                screenshot_line(&screenshot)
            }
        }
        Request::PickColor(_) => {
            let picked: PickColorReply = parse(ok)?;
            match picked.color {
                Some(color) => {
                    let mut text = format!("{} (r {:.4}, g {:.4}, b {:.4})", color.hex, color.r, color.g, color.b);
                    if let (Some(x), Some(y)) = (picked.x, picked.y) {
                        write!(text, " at {x},{y}").unwrap();
                    }
                    if let Some(output) = picked.output {
                        write!(text, " on {output}").unwrap();
                    }
                    text
                }
                None => "Cancelled".into(),
            }
        }
        Request::RegisterBind(_) => bind(&parse::<BindReply>(ok)?.bind),
        Request::ClipboardHistory(_) => {
            let ClipboardHistoryReply { entries, total, offset } = parse(ok)?;
            if entries.is_empty() {
                "No clipboard entries".into()
            } else {
                let mut lines: Vec<String> = entries.iter().map(clipboard_entry).collect();
                let shown = entries.len() as u32;
                if offset + shown < total {
                    lines.push(format!("({} of {total}; --offset {} for more)", offset + shown, offset + shown));
                }
                lines.join("\n")
            }
        }
        Request::ClipboardEntry(params) => {
            let reply: ClipboardEntryReply = parse(ok)?;
            // With `-o -` the content went to stdout; nothing else may.
            if params.fd {
                String::new()
            } else {
                reply.text.unwrap_or_default()
            }
        }
        Request::ClipboardCopy(_) | Request::ClipboardDelete(_) | Request::ClipboardClear(_) | Request::ClipboardSet(_) => {
            String::new()
        }
        Request::IdentifyOutputs(_) | Request::OutputSettings(_) | Request::PreviewOutputs(_) | Request::KeepOutputPreview(_)
        | Request::RevertOutputPreview(_) | Request::OutputPreviewStatus(_) | Request::CaptureChord(_) => serde_json::to_string_pretty(&ok).map_err(|e| e.to_string())?,
    })
}

fn parse<T: DeserializeOwned>(ok: Value) -> Result<T, String> {
    serde_json::from_value(ok).map_err(|err| format!("malformed reply: {err}"))
}

/// A kebab-case enum value as its wire word.
fn word<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(word)) => word,
        Ok(other) => other.to_string(),
        Err(_) => "?".into(),
    }
}

/// One line of the history: `ID  kind  size  app  time  preview`.
fn clipboard_entry(entry: &ClipboardEntry) -> String {
    let what = match entry.kind {
        ClipboardKind::Image => format!(
            "image {}x{} ({})",
            entry.width.unwrap_or(0),
            entry.height.unwrap_or(0),
            byte_size(entry.bytes)
        ),
        ClipboardKind::Files => format!("files ({})", entry.count.unwrap_or(0)),
        kind => format!("{} ({})", kind.as_str(), byte_size(entry.bytes)),
    };
    let mut line = format!("{}  {what}", entry.id);
    if let Some(app) = &entry.app_id {
        write!(line, "  {app}").unwrap();
    }
    let shown = match (&entry.preview, entry.files.first()) {
        (Some(preview), _) => preview.replace('\n', " ⏎ "),
        (None, Some(path)) => path.clone(),
        (None, None) => String::new(),
    };
    if !shown.is_empty() {
        let clipped: String = shown.chars().take(80).collect();
        write!(line, "  {clipped}{}", if shown.chars().count() > 80 { "…" } else { "" }).unwrap();
    }
    line
}

fn byte_size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn version(version: &Version) -> String {
    let mut text = format!("Skarn {}", version.compositor);
    if let Some(commit) = &version.commit {
        write!(text, " ({commit})").unwrap();
    }
    write!(text, "\nIPC {}.{}", version.ipc.major, version.ipc.minor).unwrap();
    if !version.features.is_empty() {
        write!(text, "\nFeatures: {}", version.features.join(", ")).unwrap();
    }
    text
}

fn peer(peer: &Peer) -> String {
    match (&peer.program, peer.pid) {
        (Some(program), Some(pid)) => format!("{program} (pid {pid})"),
        (None, Some(pid)) => format!("pid {pid}"),
        (Some(program), None) => program.clone(),
        (None, None) => "unknown".into(),
    }
}

fn permissions(permissions: &Permissions) -> String {
    let allowed: Vec<&str> = permissions.allowed.iter().map(|class| class.as_str()).collect();
    format!(
        "Peer: {}\nSandboxed: {}\nAllowed: {}",
        peer(&permissions.peer),
        yes_no(permissions.sandboxed),
        if allowed.is_empty() {
            "nothing".into()
        } else {
            allowed.join(", ")
        }
    )
}

/// One window, as in 02 §17.5.
pub fn window(window: &Window) -> String {
    let mut text = format!("Window {}", window.id);
    if window.focused {
        text.push_str(" (focused)");
    }
    write!(text, "\n  Title: {:?}", window.title).unwrap();
    write!(
        text,
        "\n  App: {}",
        if window.app_id.is_empty() {
            "(none)"
        } else {
            &window.app_id
        }
    )
    .unwrap();
    let mut about = Vec::new();
    if let Some(desktop) = &window.icon.desktop_id {
        about.push(desktop.clone());
    }
    if let Some(icon) = &window.icon.name {
        about.push(format!("icon {icon:?}"));
    }
    if window.xwayland {
        about.push("XWayland".into());
        if let Some(x11) = &window.x11 {
            about.push(format!("class {:?}, instance {:?}", x11.class, x11.instance));
        }
    }
    if !about.is_empty() {
        write!(text, " ({})", about.join(", ")).unwrap();
    }
    if let Some(pid) = window.pid {
        write!(text, "\n  PID: {pid}").unwrap();
        if let Some(program) = &window.program {
            write!(text, " ({program})").unwrap();
        }
    }
    let place = match (&window.workspace, &window.output) {
        (Some(workspace), Some(output)) => format!("Workspace {workspace} on {output}"),
        (Some(workspace), None) => format!("Workspace {workspace}"),
        (None, Some(output)) => format!("On {output}"),
        (None, None) => "Nowhere".into(),
    };
    let geometry = window.geometry;
    let frame = window.frame;
    write!(
        text,
        "\n  {place}, at {},{} size {}x{}",
        geometry.x, geometry.y, geometry.width, geometry.height
    )
    .unwrap();
    if frame != geometry {
        write!(
            text,
            " (frame {}x{} at {},{})",
            frame.width, frame.height, frame.x, frame.y
        )
        .unwrap();
    }
    let mut state = vec!["floating"];
    for (on, name) in [
        (window.minimized, "minimized"),
        (window.maximized, "maximized"),
        (window.fullscreen, "fullscreen"),
        (window.urgent, "urgent"),
        (window.modal, "modal"),
        (!window.visible, "hidden"),
        (window.captured, "captured"),
        (window.idle_inhibiting, "inhibiting idle"),
    ] {
        if on {
            state.push(name);
        }
    }
    write!(text, "\n  State: {}", state.join(", ")).unwrap();
    if !window.tags.is_empty() {
        write!(text, "\n  Tags: {}", window.tags.join(", ")).unwrap();
    }
    // Only when something is set, so a desktop without rules reads as before.
    if window.effects != Effects::default() {
        let effects = &window.effects;
        write!(
            text,
            "\n  Effects: opacity {}, blur {}",
            effects.opacity,
            word(&effects.blur)
        )
        .unwrap();
        if !effects.rules.is_empty() {
            let rules: Vec<String> = effects.rules.iter().map(u32::to_string).collect();
            write!(text, ", window rules {}", rules.join(", ")).unwrap();
        }
    }
    text
}

fn workspace(workspace: &Workspace) -> String {
    let mut text = format!("Workspace {}", workspace.id);
    if workspace.label != workspace.id {
        write!(text, " {:?}", workspace.label).unwrap();
    }
    if let Some(output) = &workspace.output {
        write!(text, " on {output}").unwrap();
    }
    let mut state = Vec::new();
    for (on, name) in [
        (workspace.focused, "focused"),
        (workspace.active && !workspace.focused, "active"),
        (workspace.urgent, "urgent"),
        (workspace.persistent, "persistent"),
        (workspace.has_fullscreen, "fullscreen"),
    ] {
        if on {
            state.push(name);
        }
    }
    if !state.is_empty() {
        write!(text, " ({})", state.join(", ")).unwrap();
    }
    let s = if workspace.windows == 1 { "" } else { "s" };
    write!(text, ": {} window{s}", workspace.windows).unwrap();
    text
}

fn output(output: &Output) -> String {
    let mut text = format!("Output {}", output.name);
    if !output.description.is_empty() {
        write!(text, " {:?}", output.description).unwrap();
    }
    if output.focused {
        text.push_str(" (focused)");
    }
    let logical = output.logical;
    write!(
        text,
        "\n  {}x{} at {},{}, scale {}",
        logical.width, logical.height, logical.x, logical.y, output.scale
    )
    .unwrap();
    if output.transform != "normal" && !output.transform.is_empty() {
        write!(text, ", transform {}", output.transform).unwrap();
    }
    if let Some(mode) = output.mode {
        write!(
            text,
            "\n  Mode: {}x{} @ {:.3} Hz",
            mode.width,
            mode.height,
            f64::from(mode.refresh_mhz) / 1000.0
        )
        .unwrap();
    }
    write!(
        text,
        "\n  Power: {}, HDR: {}{}, VRR: {}{}",
        word(&output.power),
        if output.hdr.active { "on" } else { "off" },
        if output.hdr.capable { "" } else { " (not capable)" },
        if output.vrr.active { "on" } else { "off" },
        if output.vrr.supported { "" } else { " (not supported)" },
    )
    .unwrap();
    if let Some(active) = &output.active_workspace {
        write!(text, "\n  Workspace: {active}").unwrap();
        if let Some(special) = &output.special_workspace {
            write!(text, " (with {special} shown)").unwrap();
        }
    }
    if output.overridden {
        text.push_str("\n  Overridden at runtime (configure-output)");
    }
    text
}

fn focus(focus: &Focus) -> String {
    let none = || "none".to_owned();
    format!(
        "Window: {}\nOutput: {}\nWorkspace: {}\nKeyboard: {}",
        focus.window.clone().unwrap_or_else(none),
        focus.output.clone().unwrap_or_else(none),
        focus.workspace.clone().unwrap_or_else(none),
        word(&focus.keyboard)
    )
}

fn layer(layer: &Layer) -> String {
    let geometry = layer.geometry;
    let mut text = format!("Layer {} {:?} ({})", layer.id, layer.namespace, layer.layer);
    if let Some(output) = &layer.output {
        write!(text, " on {output}").unwrap();
    }
    write!(
        text,
        ", at {},{} size {}x{}",
        geometry.x, geometry.y, geometry.width, geometry.height
    )
    .unwrap();
    if layer.exclusive_zone > 0 {
        write!(text, ", exclusive {}", layer.exclusive_zone).unwrap();
    }
    if layer.focused {
        text.push_str(", focused");
    }
    if let Some(program) = &layer.program {
        write!(text, ", {program}").unwrap();
    }
    text
}

fn keyboard(keyboard: &Keyboard) -> String {
    let mut text = String::from("Layouts:");
    for (index, layout) in keyboard.layouts.iter().enumerate() {
        write!(text, "\n  {index}: {} ({}", layout.name, layout.short).unwrap();
        if !layout.variant.is_empty() {
            write!(text, ", {}", layout.variant).unwrap();
        }
        text.push(')');
        if index as u32 == keyboard.current {
            text.push_str(" (current)");
        }
    }
    write!(
        text,
        "\nRepeat: {} ms, {} Hz\nCaps Lock: {}, Num Lock: {}",
        keyboard.repeat_delay,
        keyboard.repeat_rate,
        if keyboard.caps_lock { "on" } else { "off" },
        if keyboard.num_lock { "on" } else { "off" }
    )
    .unwrap();
    text
}

fn device(device: &InputDevice) -> String {
    format!(
        "{}: {} ({})",
        device.sysname,
        device.name,
        device.capabilities.join(", ")
    )
}

fn cursor(cursor: &Cursor) -> String {
    let mut text = format!("{:.1},{:.1}", cursor.x, cursor.y);
    if let Some(output) = &cursor.output {
        write!(text, " on {output} ({:.1},{:.1})", cursor.output_x, cursor.output_y).unwrap();
    }
    write!(text, ", over {}", word(&cursor.over)).unwrap();
    if let Some(window) = &cursor.window {
        write!(text, " {window}").unwrap();
    } else if let Some(layer) = cursor.layer {
        write!(text, " {layer}").unwrap();
    }
    if cursor.hidden {
        text.push_str(" (hidden)");
    }
    text
}

fn bind(bind: &Bind) -> String {
    let what = match (&bind.action, &bind.app_id) {
        (Some(action), _) => action.to_string(),
        (None, Some(app)) => format!("shortcut of {app}"),
        (None, None) => bind.description.clone(),
    };
    let mut text = format!("{}: {what} ({}", bind.chord, word(&bind.source));
    if let Some(owner) = &bind.owner {
        write!(text, ", {}", peer(owner)).unwrap();
    }
    text.push(')');
    text
}

fn config(config: &ConfigInfo) -> String {
    let mut text = format!("Config {}: {}", config.path, if config.ok { "OK" } else { "error" });
    if let Some(error) = &config.error {
        write!(text, "\n  {error}").unwrap();
    }
    write!(text, "\n  Reloads: {}", config.reloads).unwrap();
    text
}

fn target(target: &CaptureTarget) -> String {
    match target {
        CaptureTarget::Output(name) => format!("output {name}"),
        CaptureTarget::Window(id) => format!("window {id}"),
        CaptureTarget::AllOutputs => "all outputs".into(),
        CaptureTarget::Region(rect) => format!("region {},{} {}x{}", rect.x, rect.y, rect.width, rect.height),
    }
}

fn capture(session: &CaptureSession) -> String {
    format!(
        "Capture {} ({}): {} for {}{}",
        session.id,
        session.kind,
        target(&session.target),
        peer(&session.client),
        if session.portal { ", through the portal" } else { "" }
    )
}

fn session(session: &SessionState) -> String {
    let mut text = format!(
        "Locked: {}\nIdle inhibited: {}",
        yes_no(session.locked),
        yes_no(session.idle_inhibited)
    );
    if !session.lock_held_by.is_empty() {
        write!(text, "\nAuto-lock held off by: {}", session.lock_held_by.join(", ")).unwrap();
    }
    if !session.screen_off_held_by.is_empty() {
        write!(text, "\nScreen-off held off by: {}", session.screen_off_held_by.join(", ")).unwrap();
    }
    if let Some(ms) = session.last_activity_ms {
        write!(text, "\nLast input at: {ms} ms").unwrap();
    }
    text
}

fn screenshot_line(screenshot: &ScreenshotInfo) -> String {
    match &screenshot.path {
        Some(path) => path.clone(),
        None => match screenshot.clipboard {
            Some(_) => "Copied to the clipboard".into(),
            None => format!("Screenshot {} taken", screenshot.id),
        },
    }
}

/// What an action did, from its reply.
pub fn action_reply(action: &Action, reply: &ActionReply) -> String {
    let mut parts = Vec::new();
    if let Some(window) = &reply.window {
        parts.push(format!("window {window}"));
    }
    if let Some(workspace) = &reply.workspace {
        parts.push(format!("workspace {workspace}"));
    }
    if let Some(output) = &reply.output {
        parts.push(format!("output {output}"));
    }
    if let Some(outputs) = &reply.outputs {
        parts.push(format!("outputs {}", outputs.join(", ")));
    }
    if let Some(pid) = reply.pid {
        parts.push(format!("pid {pid}"));
    }
    if let Some(layout) = reply.layout {
        parts.push(format!("layout {layout}"));
    }
    if let Some(config) = &reply.config {
        parts.push(match &config.error {
            None => format!("config {} loaded", config.path),
            Some(error) => format!("config error: {error}"),
        });
    }
    if let Some(stopped) = reply.stopped {
        parts.push(format!("{stopped} stopped"));
    }
    if let Some(screenshot) = &reply.screenshot {
        parts.push(screenshot_line(screenshot));
    }
    if parts.is_empty() {
        format!("{}: done", action.name())
    } else {
        format!("{}: {}", action.name(), parts.join(", "))
    }
}

/// One line for an event of `event-stream`; `None` for `done`, which only closes a batch.
pub fn event_line(event: &Event) -> Option<String> {
    Some(match event {
        Event::WindowsSnapshot { windows } => format!("Windows: {}", windows.len()),
        Event::WindowOpened { window } => format!(
            "Window opened: {} {:?}{}",
            window.id,
            window.title,
            window
                .workspace
                .as_ref()
                .map(|workspace| format!(" on workspace {workspace}"))
                .unwrap_or_default()
        ),
        Event::WindowChanged { window, changed } => {
            format!(
                "Window changed: {} {:?} ({})",
                window.id,
                window.title,
                changed.join(", ")
            )
        }
        Event::WindowClosed { id } => format!("Window closed: {id}"),
        Event::WindowIconChanged { id, .. } => format!("Window icon changed: {id}"),
        Event::WorkspacesSnapshot { workspaces } => format!("Workspaces: {}", workspaces.len()),
        Event::WorkspaceCreated { workspace } => format!("Workspace created: {}", workspace.id),
        Event::WorkspaceChanged { workspace, changed } => {
            format!("Workspace changed: {} ({})", workspace.id, changed.join(", "))
        }
        Event::WorkspaceRemoved { id } => format!("Workspace removed: {id}"),
        Event::OutputsSnapshot { outputs } => format!("Outputs: {}", outputs.len()),
        Event::OutputAdded { output } => format!("Output added: {}", output.name),
        Event::OutputChanged { output, changed } => {
            format!("Output changed: {} ({})", output.name, changed.join(", "))
        }
        Event::ChordCaptureProgress { modifiers } => format!("Press the keys: {modifiers}"),
        Event::OutputSettingsChanged {} => "Connected monitor inventory changed".into(),
        Event::OutputRemoved { name } => format!("Output removed: {name}"),
        Event::FocusChanged { focus } => format!("Focus: {}", focus.window.clone().unwrap_or_else(|| "none".into())),
        Event::KeyboardChanged { keyboard } => {
            let layout = keyboard
                .layouts
                .get(keyboard.current as usize)
                .map(|layout| layout.name.clone())
                .unwrap_or_default();
            format!("Keyboard: {layout}")
        }
        Event::CursorChanged { cursor } => format!("Cursor: {}", self::cursor(cursor)),
        Event::LayersSnapshot { layers } => format!("Layer surfaces: {}", layers.len()),
        Event::LayerAdded { layer } => format!("Layer added: {}", self::layer(layer)),
        Event::LayerChanged { layer, changed } => format!("Layer changed: {} ({})", layer.id, changed.join(", ")),
        Event::LayerRemoved { id } => format!("Layer removed: {id}"),
        Event::BindsSnapshot { binds } => format!("Binds: {}", binds.len()),
        Event::BindAdded { bind } => format!("Bind added: {}", self::bind(bind)),
        Event::BindRemoved { id } => format!("Bind removed: {id}"),
        Event::BindTriggered { id, state } => format!("Bind {state}: {id}"),
        Event::BindRevoked { id, reason } => format!("Bind revoked: {id} ({reason})"),
        Event::ConfigChanged { config } => format!("Config: {}", self::config(config).replace('\n', ",")),
        Event::CaptureChanged { sessions } => format!("Captures: {}", sessions.len()),
        Event::ScreenshotTaken { screenshot } => format!("Screenshot taken: {}", screenshot_line(screenshot)),
        Event::SessionChanged { session } => format!(
            "Session: locked {}, idle inhibited {}",
            yes_no(session.locked),
            yes_no(session.idle_inhibited)
        ),
        Event::InputDevicesChanged { devices } => format!("Input devices: {}", devices.len()),
        Event::ClipboardSnapshot { entries } => format!("Clipboard entries: {}", entries.len()),
        Event::ClipboardChanged { change, id, entry } => match (change, entry) {
            (ClipboardChange::Added, Some(entry)) => format!("Clipboard entry added: {}", clipboard_entry(entry)),
            (ClipboardChange::Cleared, _) => "Clipboard history cleared".into(),
            (_, _) => format!("Clipboard entry {}: {id}", word(change)),
        },
        Event::Custom { name, data, .. } => format!("Custom event {name}: {data}"),
        Event::Done { .. } => return None,
        Event::EventsLost { count } => format!("Events lost: {count}"),
        Event::Unsubscribed { topics, reason } => {
            let topics: Vec<&str> = topics.iter().map(|topic| topic.as_str()).collect();
            format!("Unsubscribed from {} ({reason})", topics.join(", "))
        }
        Event::Shutdown { reason } => format!("Shutdown: {reason}"),
        Event::Unknown => return None,
    })
}
