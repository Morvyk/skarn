//! `e2e-x11-window`: an X11 window of one colour on the session's XWayland (`DISPLAY`), for the
//! end-to-end tests (04 §4.5).
//!
//! ```text
//! e2e-x11-window [--class CLASS] [--title TITLE] [--size WxH] [--colour RRGGBB]
//!                [--icon-colour RRGGBB] [--urgent] [--state fullscreen|maximized]
//! ```
//!
//! The window sets `WM_CLASS` (instance and class both `CLASS`), `WM_NAME` and `_NET_WM_NAME`,
//! `_NET_WM_PID`, and with `--icon-colour` a 32×32 `_NET_WM_ICON` of that colour; `--urgent`
//! sets the urgency hint of `WM_HINTS`. `--state` puts the state in `_NET_WM_STATE` before the
//! window is mapped, the way SDL and Wine open a game that starts fullscreen (EWMH: the window
//! manager honours what it finds there). The X server paints it with its background pixel, so it
//! needs no drawing of its own. It prints `{"event":"mapped","window":ID}` once mapped and runs
//! until killed or closed (`WM_DELETE_WINDOW`).

use std::process::ExitCode;

use serde_json::json;
use skarn_e2e::wl::{arg_value, emit, has_flag, parse_colour, parse_size};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass};
use x11rb::wrapper::ConnectionExt as _;

/// The icon's size.
const ICON_SIZE: u32 = 32;
/// `WM_HINTS` flag: the urgency hint is set.
const URGENCY_HINT: u32 = 1 << 8;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("e2e-x11-window: {err}");
            emit(json!({ "error": err }));
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), String> {
    let class = arg_value(args, "--class").unwrap_or("e2e-x11-window");
    let title = arg_value(args, "--title").unwrap_or(class);
    let [r, g, b] = parse_colour(arg_value(args, "--colour").unwrap_or("0000ff"))?;
    let (width, height) = parse_size(arg_value(args, "--size").unwrap_or("400x300"))?;
    let err = |e: &dyn std::fmt::Display| e.to_string();

    let (conn, screen_num) = x11rb::connect(None).map_err(|e| format!("cannot connect to X: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let window = conn.generate_id().map_err(|e| err(&e))?;
    let pixel = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        screen.root,
        0,
        0,
        width as u16,
        height as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .background_pixel(pixel)
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::EXPOSURE),
    )
    .map_err(|e| err(&e))?;

    let atom = |name: &str| -> Result<u32, String> {
        Ok(conn
            .intern_atom(false, name.as_bytes())
            .map_err(|e| err(&e))?
            .reply()
            .map_err(|e| err(&e))?
            .atom)
    };
    let utf8 = atom("UTF8_STRING")?;
    let wm_protocols = atom("WM_PROTOCOLS")?;
    let wm_delete = atom("WM_DELETE_WINDOW")?;

    let mut wm_class = Vec::new();
    for part in [class, class] {
        wm_class.extend_from_slice(part.as_bytes());
        wm_class.push(0);
    }
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        &wm_class,
    )
    .map_err(|e| err(&e))?;
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    )
    .map_err(|e| err(&e))?;
    conn.change_property8(PropMode::REPLACE, window, atom("_NET_WM_NAME")?, utf8, title.as_bytes())
        .map_err(|e| err(&e))?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        atom("_NET_WM_PID")?,
        AtomEnum::CARDINAL,
        &[std::process::id()],
    )
    .map_err(|e| err(&e))?;
    conn.change_property32(PropMode::REPLACE, window, wm_protocols, AtomEnum::ATOM, &[wm_delete])
        .map_err(|e| err(&e))?;
    if let Some(text) = arg_value(args, "--icon-colour") {
        let [r, g, b] = parse_colour(text)?;
        let argb = 0xff00_0000 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
        let mut icon = vec![ICON_SIZE, ICON_SIZE];
        icon.extend(std::iter::repeat_n(argb, (ICON_SIZE * ICON_SIZE) as usize));
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atom("_NET_WM_ICON")?,
            AtomEnum::CARDINAL,
            &icon,
        )
        .map_err(|e| err(&e))?;
    }
    if has_flag(args, "--urgent") {
        // flags, input, initial_state, icon_pixmap, icon_window, icon_x, icon_y, icon_mask,
        // window_group
        let hints = [URGENCY_HINT, 0, 0, 0, 0, 0, 0, 0, 0];
        conn.change_property32(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_HINTS,
            AtomEnum::WM_HINTS,
            &hints,
        )
        .map_err(|e| err(&e))?;
    }
    if let Some(state) = arg_value(args, "--state") {
        let states = match state {
            "fullscreen" => vec![atom("_NET_WM_STATE_FULLSCREEN")?],
            "maximized" => vec![
                atom("_NET_WM_STATE_MAXIMIZED_VERT")?,
                atom("_NET_WM_STATE_MAXIMIZED_HORZ")?,
            ],
            other => return Err(format!("--state {other}: fullscreen or maximized")),
        };
        conn.change_property32(PropMode::REPLACE, window, atom("_NET_WM_STATE")?, AtomEnum::ATOM, &states)
            .map_err(|e| err(&e))?;
    }
    conn.map_window(window).map_err(|e| err(&e))?;
    conn.flush().map_err(|e| err(&e))?;

    loop {
        match conn.wait_for_event().map_err(|e| err(&e))? {
            Event::MapNotify(_) => emit(json!({ "event": "mapped", "window": window })),
            Event::ClientMessage(message) if message.data.as_data32()[0] == wm_delete => {
                emit(json!({ "event": "closed" }));
                return Ok(());
            }
            Event::DestroyNotify(_) => return Ok(()),
            _ => {}
        }
    }
}
