//! The clipboard that outlives its owner, the X11 bridge and the history over the IPC (CL-1 ...):
//! the real Skarn with the panel helper and XWayland, Wayland clients through `e2e-probe clip-set`
//! and `clip-get`, X11 ones through `e2e-x11-clip`.

use std::time::Duration;

use serde_json::{Value, json};
use skarn_e2e::*;

const OUTPUT: &str = "HEADLESS-1";
const UTF8: &str = "text/plain;charset=utf-8";

fn builder() -> SessionBuilder {
    SessionBuilder::new()
        .no_outputs()
        .output(OUTPUT, 1280, 720, 60)
        .panel()
        .xwayland()
}

fn wait_service(s: &Session, service: &str, state: &str) {
    wait_until(
        &format!("the panel helper's {service} to be {state}"),
        PATIENCE,
        || {
            (s.panel_stats()
                .helpers
                .panel
                .services
                .get(service)
                .map(String::as_str)
                == Some(state))
            .then_some(())
        },
    );
}

/// The number of entries the helper holds.
fn entries(s: &Session) -> u64 {
    s.panel_stats()
        .helpers
        .panel
        .domains
        .get("clipboard")
        .map_or(0, |domain| domain.objects)
}

/// A Wayland client that owns the selection, made of `types` (`--mime M --data TEXT | --file PATH`).
fn hold(s: &Session, types: &[&str]) -> Client {
    let mut args = vec!["clip-set"];
    args.extend_from_slice(types);
    let holder = probes::spawn(s, &args);
    holder.wait_json(|line| line["event"] == "set");
    holder
}

/// What a Wayland client reads of the selection as `mime` (`None`: the default text type).
fn wayland_get(s: &Session, mime: Option<&str>) -> Value {
    let mut args = vec!["clip-get"];
    if let Some(mime) = mime {
        args.extend(["--mime", mime]);
    }
    probes::run(s, &args, PATIENCE)
        .pop()
        .expect("clip-get printed nothing")
}

fn wait_text(s: &Session, text: &str) -> Value {
    wait_until(&format!("the selection to be {text:?}"), PATIENCE, || {
        let got = wayland_get(s, None);
        (got["text"] == text).then_some(got)
    })
}

/// Lets the compositor finish reading a new selection (it has no event of its own).
fn settle() {
    std::thread::sleep(Duration::from_millis(300));
}

/// An X11 window with the keyboard focus: X clients read the clipboard only while one has it.
fn focused_x11_window(s: &Session) -> Client {
    let window = s.spawn(&["e2e-x11-window", "--class", "e2e-x11-focus"]);
    window.wait_json(|line| line["event"] == "mapped");
    s.wait_window(|w| w.xwayland && w.app_id == "e2e-x11-focus" && w.visible && w.focused);
    window
}

/// `e2e-x11-clip get ARGS`: its answer line.
fn x11_get(s: &Session, args: &[&str]) -> Value {
    let mut argv = vec!["e2e-x11-clip", "get"];
    argv.extend_from_slice(args);
    let client = s.spawn(&argv);
    wait_until("e2e-x11-clip get to answer", PATIENCE, || {
        client.json_lines().into_iter().find(|line| {
            line.get("bytes").is_some()
                || line.get("targets").is_some()
                || line.get("error").is_some()
        })
    })
}

scenario! {
    /// CL-1: a selection outlives the client that owned it: every type it offered is still
    /// there, served by Skarn, after the owner is killed; it is recorded once.
    fn cl_1_a_selection_outlives_its_owner() -> Result<(), Skip> {
        gate()?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let mut owner = hold(&s, &["--mime", UTF8, "--data", "kept", "--mime", "text/html", "--data", "<b>kept</b>"]);
        wait_until("the copy in the history", PATIENCE, || (entries(&s) == 1).then_some(()));
        settle();
        owner.kill();
        wait_text(&s, "kept");
        let html = wayland_get(&s, Some("text/html"));
        assert_eq!(html["text"], "<b>kept</b>", "{html}");
        settle();
        assert_eq!(entries(&s), 1, "taking over is not a new copy");
        Ok(())
    }
}

scenario! {
    /// CL-2: a password manager's secret is not kept when its owner goes (nor recorded); the
    /// clipboard is empty afterwards.
    fn cl_2_a_secret_goes_with_its_owner() -> Result<(), Skip> {
        gate()?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let mut owner = hold(
            &s,
            &["--mime", UTF8, "--data", "hunter2", "--mime", "x-kde-passwordManagerHint", "--data", "secret"],
        );
        settle();
        owner.kill();
        wait_until("an empty clipboard", PATIENCE, || {
            let got = wayland_get(&s, None);
            got["mimes"].as_array().is_some_and(|mimes| mimes.is_empty()).then_some(())
        });
        assert_eq!(entries(&s), 0);
        Ok(())
    }
}

scenario! {
    /// CL-3: the history over the IPC follows the copies (text, image), `clipboard-entry` fetches a
    /// text, `clipboard-copy` puts an entry back on the clipboard, `clipboard-delete` and
    /// `clipboard-clear` forget, and `clipboard-set` makes Skarn the owner.
    fn cl_3_the_history_over_the_ipc() -> Result<(), Skip> {
        gate()?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let cover = skarn_e2e::dirs::fixtures().join("art").join("cover.png");
        let cover = cover.to_str().expect("a UTF-8 path");
        let version = s.ipc().request("version", Value::Null).expect("version");
        assert!(version["features"].as_array().unwrap().contains(&json!("clipboard-history")), "{version}");

        let _alpha = hold(&s, &["--mime", UTF8, "--data", "alpha"]);
        wait_until("alpha", PATIENCE, || (entries(&s) == 1).then_some(()));
        let _image = hold(&s, &["--mime", "image/png", "--file", cover]);
        wait_until("the image", PATIENCE, || (entries(&s) == 2).then_some(()));

        let history = wait_until("both entries over the IPC", PATIENCE, || {
            let reply = s.ipc().request("clipboard-history", json!({})).ok()?;
            (reply["total"] == 2).then_some(reply)
        });
        let list = history["entries"].as_array().unwrap();
        assert_eq!(list[0]["kind"], "image", "{history}");
        assert!(list[0]["width"].as_u64().unwrap() > 0 && list[0]["bytes"].as_u64().unwrap() > 0);
        assert_eq!(list[0]["preview"], Value::Null);
        assert_eq!((list[1]["kind"].as_str(), list[1]["preview"].as_str()), (Some("text"), Some("alpha")));
        let (image_id, alpha_id) = (list[0]["id"].as_u64().unwrap(), list[1]["id"].as_u64().unwrap());
        let found = s.ipc().request("clipboard-history", json!({"text": "alp"})).expect("a filter");
        assert_eq!(found["total"], 1);

        let entry = s.ipc().request("clipboard-entry", json!({"id": alpha_id})).expect("the text");
        assert_eq!((entry["text"].as_str(), entry["mime"].as_str()), (Some("alpha"), Some(UTF8)));
        assert!(s.ipc().request("clipboard-entry", json!({"id": image_id})).is_err(), "a picture needs an fd");

        // Putting the older entry back makes it the clipboard, and the newest entry.
        s.ipc().request("clipboard-copy", json!({"id": alpha_id})).expect("copy");
        wait_text(&s, "alpha");
        let moved = s.ipc().request("clipboard-history", json!({"limit": 1})).expect("history");
        assert_eq!(moved["entries"][0]["preview"], "alpha", "{moved}");
        assert_ne!(moved["entries"][0]["id"].as_u64(), Some(alpha_id), "it has a new id");

        s.ipc().request("clipboard-delete", json!({"id": image_id})).expect("delete");
        assert_eq!(s.ipc().request("clipboard-history", json!({})).unwrap()["total"], 1);
        s.ipc().request("clipboard-clear", Value::Null).expect("clear");
        assert_eq!(s.ipc().request("clipboard-history", json!({})).unwrap()["total"], 0);

        s.ipc().request("clipboard-set", json!({"text": "from the ipc"})).expect("set");
        wait_text(&s, "from the ipc");
        Ok(())
    }
}

scenario! {
    /// CL-4: X11 to Wayland and back: a copy in an X11 client is read by a Wayland client and
    /// recorded; a Wayland copy is read by an X11 client (it needs a focused X11 window), `TARGETS`
    /// carries the Wayland types, and an entry put back from the history is readable by X11 too.
    fn cl_4_the_x11_bridge() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("Xwayland")?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let _focus = focused_x11_window(&s);

        let mut x_owner = s.spawn(&["e2e-x11-clip", "set", "--mime", "UTF8_STRING", "--data", "grüße from X"]);
        x_owner.wait_json(|line| line["event"] == "set");
        wait_text(&s, "grüße from X");
        wait_until("the X copy in the history", PATIENCE, || (entries(&s) == 1).then_some(()));
        let listed = s.ipc().request("clipboard-history", json!({})).expect("history");
        assert_eq!(listed["entries"][0]["preview"], "grüße from X", "{listed}");

        // Wayland to X.
        let _wayland = hold(
            &s,
            &["--mime", UTF8, "--data", "from Wayland", "--mime", "image/png", "--data", "png-bytes"],
        );
        let targets = x11_get(&s, &["--target", "TARGETS"]);
        let names: Vec<&str> = targets["targets"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(names.contains(&"UTF8_STRING") && names.contains(&"image/png"), "{targets}");
        assert_eq!(x11_get(&s, &[])["text"], "from Wayland");
        assert_eq!(x11_get(&s, &["--target", "image/png"])["text"], "png-bytes");

        // An entry of the history put back is readable by the X client too.
        let first = listed["entries"][0]["id"].as_u64().unwrap();
        s.ipc().request("clipboard-copy", json!({"id": first})).expect("copy");
        wait_until("the X text back", PATIENCE, || (x11_get(&s, &[])["text"] == "grüße from X").then_some(()));
        x_owner.kill();
        Ok(())
    }
}

scenario! {
    /// CL-5: a big text crosses in both directions with INCR, byte for byte.
    fn cl_5_big_transfers_use_incr() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("Xwayland")?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let _focus = focused_x11_window(&s);
        let big: String = (0..(600usize << 10)).map(|n| char::from(b'a' + (n % 26) as u8)).collect();
        let file = s.dirs().logs.join("big.txt");
        std::fs::write(&file, &big).expect("the big text");
        let file = file.to_str().expect("a UTF-8 path");

        // X to Wayland, which the XWM writes to the reader itself. (Smithay 0.7's XWM led it with
        // the 4-byte size of the INCR announcement, and git main's could end it after the first
        // piece: vendor/smithay/SKARN.md.)
        let mut x_owner = s.spawn(&["e2e-x11-clip", "set", "--mime", "UTF8_STRING", "--file", file]);
        x_owner.wait_json(|line| line["event"] == "set");
        let out = s.dirs().logs.join("from-x.txt");
        let got = probes::run(&s, &["clip-get", "--out", out.to_str().unwrap()], PATIENCE).pop().expect("clip-get");
        assert_eq!(got["bytes"].as_u64(), Some(big.len() as u64), "{got}");
        assert!(std::fs::read(&out).unwrap() == big.as_bytes());
        x_owner.kill();

        // Wayland to X, from a live owner (Smithay's XWM ends an INCR transfer early when its source
        // is slow to write; Skarn reads the owner whole first), then from Skarn's copy once the
        // owner is gone.
        let mut owner = hold(&s, &["--mime", UTF8, "--file", file]);
        let live = x11_get(&s, &[]);
        assert_eq!(live["bytes"].as_u64(), Some(big.len() as u64), "{live}");
        settle();
        owner.kill();
        wait_until("Skarn's copy", PATIENCE, || {
            (wayland_get(&s, None)["bytes"].as_u64() == Some(big.len() as u64)).then_some(())
        });
        let out = s.dirs().logs.join("to-x.txt");
        let got = x11_get(&s, &["--out", out.to_str().unwrap()]);
        assert_eq!(got["bytes"].as_u64(), Some(big.len() as u64), "{got}");
        assert!(std::fs::read(&out).unwrap() == big.as_bytes());
        Ok(())
    }
}

scenario! {
    /// CL-6: an X11 owner that exits leaves its text to Skarn, which serves Wayland and X11
    /// clients.
    fn cl_6_an_x11_owner_that_exits_is_persisted() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("Xwayland")?;
        let s = builder().start()?;
        wait_service(&s, "clipboard", "ok");
        let _focus = focused_x11_window(&s);
        let mut x_owner = s.spawn(&["e2e-x11-clip", "set", "--mime", "UTF8_STRING", "--data", "outlives X"]);
        x_owner.wait_json(|line| line["event"] == "set");
        wait_text(&s, "outlives X");
        settle();
        x_owner.kill();
        wait_text(&s, "outlives X");
        assert_eq!(x11_get(&s, &[])["text"], "outlives X");
        Ok(())
    }
}
