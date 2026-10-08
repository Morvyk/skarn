//! `e2e-x11-clip`: an X11 clipboard client of the session's XWayland (`DISPLAY`), for the end-to-end
//! tests of the selection bridge.
//!
//! ```text
//! e2e-x11-clip set [--selection PRIMARY|CLIPBOARD] (--mime TARGET (--data TEXT | --file PATH))…
//! e2e-x11-clip get [--selection PRIMARY|CLIPBOARD] [--target TARGET] [--out PATH]
//! ```
//!
//! `set` owns the selection (the clipboard by default), prints `{"event":"set"}` once it does and
//! serves `TARGETS` and each given target until killed or until it loses the selection; a target
//! over 128 KiB is sent with INCR. `UTF8_STRING` is the usual text target. `get` asks the
//! selection's owner for `TARGET` (`UTF8_STRING` by default; `TARGETS` lists the owner's targets),
//! follows INCR, and prints `{"targets":[…]}` or `{"bytes":N,"text":…}` (`null` for bytes that
//! are not UTF-8), writing the bytes to `--out` when given; it fails when nobody owns it or the
//! owner refuses.

use std::{
    process::ExitCode,
    time::{Duration, Instant},
};

use serde_json::json;
use skarn_e2e::wl::{arg_value, emit};
use x11rb::{
    connection::Connection,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt, CreateWindowAux, EventMask,
            PropMode, SELECTION_NOTIFY_EVENT, SelectionNotifyEvent, Window, WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// Targets longer than this are sent in pieces (INCR).
const INCR_THRESHOLD: usize = 128 << 10;
/// The size of one INCR piece.
const CHUNK: usize = 64 << 10;
const TIMEOUT: Duration = Duration::from_secs(15);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("e2e-x11-clip: {err}");
            emit(json!({ "error": err }));
            ExitCode::FAILURE
        }
    }
}

struct X {
    conn: RustConnection,
    window: Window,
}

impl X {
    fn atom(&self, name: &str) -> Result<Atom, String> {
        Ok(self
            .conn
            .intern_atom(false, name.as_bytes())
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?
            .atom)
    }

    fn name(&self, atom: Atom) -> Result<String, String> {
        let reply = self
            .conn
            .get_atom_name(atom)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&reply.name).into_owned())
    }
}

fn connect() -> Result<X, String> {
    let (conn, screen_num) =
        x11rb::connect(None).map_err(|e| format!("cannot connect to X: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let window = conn.generate_id().map_err(|e| e.to_string())?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        screen.root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )
    .map_err(|e| e.to_string())?;
    conn.flush().map_err(|e| e.to_string())?;
    Ok(X { conn, window })
}

fn run(args: &[String]) -> Result<(), String> {
    let x = connect()?;
    let selection = x.atom(arg_value(args, "--selection").unwrap_or("CLIPBOARD"))?;
    match args.first().map(String::as_str) {
        Some("set") => set(&x, selection, args),
        Some("get") => get(&x, selection, args),
        _ => Err("usage: e2e-x11-clip set|get …".into()),
    }
}

/// The `--mime T --data D | --file P` pairs, in order.
fn offers(args: &[String]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut offers = Vec::new();
    let mut at = 1;
    while at < args.len() {
        match args[at].as_str() {
            "--mime" => {
                let mime = args.get(at + 1).ok_or("--mime needs a target")?.clone();
                let (kind, value) = (args.get(at + 2), args.get(at + 3));
                let bytes = match (kind.map(String::as_str), value) {
                    (Some("--data"), Some(text)) => text.as_bytes().to_vec(),
                    (Some("--file"), Some(path)) => {
                        std::fs::read(path).map_err(|e| format!("{path}: {e}"))?
                    }
                    _ => return Err("--mime TARGET needs --data TEXT or --file PATH".into()),
                };
                offers.push((mime, bytes));
                at += 4;
            }
            _ => at += 1,
        }
    }
    if offers.is_empty() {
        return Err("set needs at least one --mime TARGET --data TEXT".into());
    }
    Ok(offers)
}

/// One transfer in pieces to a requestor.
struct Incr {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: Vec<u8>,
    sent: usize,
    finished: bool,
}

fn set(x: &X, selection: Atom, args: &[String]) -> Result<(), String> {
    let offers = offers(args)?;
    let mut served = Vec::new();
    for (name, bytes) in offers {
        served.push((x.atom(&name)?, bytes));
    }
    let (targets, incr_atom) = (x.atom("TARGETS")?, x.atom("INCR")?);
    x.conn
        .set_selection_owner(x.window, selection, x11rb::CURRENT_TIME)
        .map_err(|e| e.to_string())?;
    x.conn.flush().map_err(|e| e.to_string())?;
    let owner = x
        .conn
        .get_selection_owner(selection)
        .map_err(|e| e.to_string())?
        .reply()
        .map_err(|e| e.to_string())?;
    if owner.owner != x.window {
        return Err("another client owns the selection".into());
    }
    emit(json!({ "event": "set" }));
    let mut transfers: Vec<Incr> = Vec::new();
    loop {
        let event = x.conn.wait_for_event().map_err(|e| e.to_string())?;
        match event {
            Event::SelectionClear(_) => return Ok(()),
            Event::SelectionRequest(request) => {
                let property = if request.property == x11rb::NONE {
                    request.target
                } else {
                    request.property
                };
                let mut answered = x11rb::NONE;
                if request.target == targets {
                    let mut atoms = vec![targets];
                    atoms.extend(served.iter().map(|(atom, _)| *atom));
                    x.conn
                        .change_property32(
                            PropMode::REPLACE,
                            request.requestor,
                            property,
                            AtomEnum::ATOM,
                            &atoms,
                        )
                        .map_err(|e| e.to_string())?;
                    answered = property;
                } else if let Some((atom, bytes)) =
                    served.iter().find(|(atom, _)| *atom == request.target)
                {
                    if bytes.len() > INCR_THRESHOLD {
                        x.conn
                            .change_window_attributes(
                                request.requestor,
                                &ChangeWindowAttributesAux::new()
                                    .event_mask(EventMask::PROPERTY_CHANGE),
                            )
                            .map_err(|e| e.to_string())?;
                        x.conn
                            .change_property32(
                                PropMode::REPLACE,
                                request.requestor,
                                property,
                                incr_atom,
                                &[bytes.len() as u32],
                            )
                            .map_err(|e| e.to_string())?;
                        transfers.push(Incr {
                            requestor: request.requestor,
                            property,
                            target: *atom,
                            data: bytes.clone(),
                            sent: 0,
                            finished: false,
                        });
                    } else {
                        x.conn
                            .change_property8(
                                PropMode::REPLACE,
                                request.requestor,
                                property,
                                request.target,
                                bytes,
                            )
                            .map_err(|e| e.to_string())?;
                    }
                    answered = property;
                }
                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: request.time,
                    requestor: request.requestor,
                    selection: request.selection,
                    target: request.target,
                    property: answered,
                };
                x.conn
                    .send_event(false, request.requestor, EventMask::NO_EVENT, notify)
                    .map_err(|e| e.to_string())?;
                x.conn.flush().map_err(|e| e.to_string())?;
            }
            Event::PropertyNotify(change)
                if change.state == x11rb::protocol::xproto::Property::DELETE =>
            {
                if let Some(at) = transfers
                    .iter()
                    .position(|t| t.requestor == change.window && t.property == change.atom)
                {
                    let transfer = &mut transfers[at];
                    let end = (transfer.sent + CHUNK).min(transfer.data.len());
                    let piece = transfer.data[transfer.sent..end].to_vec();
                    x.conn
                        .change_property8(
                            PropMode::REPLACE,
                            transfer.requestor,
                            transfer.property,
                            transfer.target,
                            &piece,
                        )
                        .map_err(|e| e.to_string())?;
                    x.conn.flush().map_err(|e| e.to_string())?;
                    transfer.sent = end;
                    // The empty piece ends it.
                    if piece.is_empty() {
                        transfer.finished = true;
                    }
                    if transfer.finished {
                        transfers.remove(at);
                    }
                }
            }
            _ => {}
        }
    }
}

fn get(x: &X, selection: Atom, args: &[String]) -> Result<(), String> {
    let target_name = arg_value(args, "--target").unwrap_or("UTF8_STRING");
    let target = x.atom(target_name)?;
    let property = x.atom("E2E_CLIP")?;
    let incr_atom = x.atom("INCR")?;
    x.conn
        .convert_selection(x.window, selection, target, property, x11rb::CURRENT_TIME)
        .map_err(|e| e.to_string())?;
    x.conn.flush().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + TIMEOUT;
    let mut data: Vec<u8> = Vec::new();
    let mut kind: Atom = 0;
    let mut incr = false;
    let mut started = false;
    loop {
        if Instant::now() > deadline {
            return Err("timed out waiting for the owner".into());
        }
        let Some(event) = x.conn.poll_for_event().map_err(|e| e.to_string())? else {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        };
        match event {
            Event::SelectionNotify(notify) if !started => {
                if notify.property == x11rb::NONE {
                    return Err("the owner refused or nobody owns the selection".into());
                }
                started = true;
                let reply = x
                    .conn
                    .get_property(true, x.window, property, AtomEnum::ANY, 0, u32::MAX / 4)
                    .map_err(|e| e.to_string())?
                    .reply()
                    .map_err(|e| e.to_string())?;
                kind = reply.type_;
                if reply.type_ == incr_atom {
                    incr = true;
                    continue;
                }
                data = reply.value;
                break;
            }
            Event::PropertyNotify(change)
                if incr
                    && change.window == x.window
                    && change.atom == property
                    && change.state == x11rb::protocol::xproto::Property::NEW_VALUE =>
            {
                let reply = x
                    .conn
                    .get_property(true, x.window, property, AtomEnum::ANY, 0, u32::MAX / 4)
                    .map_err(|e| e.to_string())?
                    .reply()
                    .map_err(|e| e.to_string())?;
                if reply.value.is_empty() {
                    break;
                }
                data.extend_from_slice(&reply.value);
            }
            _ => {}
        }
    }
    if target_name == "TARGETS" && kind == u32::from(AtomEnum::ATOM) {
        let mut names = Vec::new();
        for chunk in data.chunks_exact(4) {
            names.push(x.name(u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))?);
        }
        emit(json!({ "targets": names }));
        return Ok(());
    }
    if let Some(out) = arg_value(args, "--out") {
        std::fs::write(out, &data).map_err(|e| format!("cannot write {out}: {e}"))?;
    }
    emit(
        json!({ "bytes": data.len(), "incr": incr, "text": std::str::from_utf8(&data).ok().filter(|_| data.len() <= 64 << 10) }),
    );
    Ok(())
}
