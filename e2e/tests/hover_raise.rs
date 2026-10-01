//! A window behind others must stay behind them when it repaints or the pointer enters it
//! (the "hover draws the window in front" report): readbacks of the part of a back window that a
//! front window covers, before and after the back window repaints under the pointer.

use skarn_e2e::testctl::LogicalRect;
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";

fn session(hdr: bool, extra_env: &[(&str, &str)]) -> Result<Session, Skip> {
    let mut builder = SessionBuilder::new().no_outputs();
    builder = if hdr { builder.hdr_output(OUT, 1920, 1080, 60) } else { builder.output(OUT, 1920, 1080, 60) };
    for (k, v) in extra_env {
        builder = builder.skarn_env(k, *v);
    }
    let mut config = String::from("[panel.wallpaper]\nenable = false\n");
    if hdr {
        config.push_str("\n[outputs.HEADLESS-1]\nhdr = \"on\"\n");
    }
    builder.config(&config).start()
}

fn place(s: &Session, app: &str, x: i32, y: i32) -> Window {
    let w = s.wait_window(|w| w.app_id == app);
    s.ipc()
        .action(serde_json::json!({ "move-window": { "id": w.id, "x": x, "y": y } }))
        .expect("move-window failed");
    s.ctl().wait_idle();
    s.wait_window(|w| w.app_id == app)
}

fn run(hdr: bool, env: &[(&str, &str)]) -> Result<(), Skip> {
    gate()?;
    let s = session(hdr, env)?;
    s.park_pointer();
    // Opened back to front: each new window is on top.
    let mut back = s.solid_window_with("hv-back", [0, 200, 0], &["--size", "700x500"]);
    s.wait_window(|w| w.app_id == "hv-back" && w.visible);
    let mut mid = s.solid_window_with("hv-mid", [0, 0, 220], &["--size", "700x500"]);
    s.wait_window(|w| w.app_id == "hv-mid" && w.visible);
    let _front = s.solid_window_with("hv-front", [220, 0, 0], &["--size", "700x500"]);
    s.wait_window(|w| w.app_id == "hv-front" && w.visible);
    let wb = place(&s, "hv-back", 300, 300);
    let wm = place(&s, "hv-mid", 500, 350);
    let wf = place(&s, "hv-front", 700, 400);
    eprintln!("back {:?} mid {:?} front {:?}", wb.geometry, wm.geometry, wf.geometry);
    s.ctl().wait_idle();
    // Where all three overlap, and where back/mid overlap beyond front.
    let triple = LogicalRect::new(wf.geometry.x + 40, wf.geometry.y + 40, 100, 100);
    let pair = LogicalRect::new(wm.geometry.x + 40, wm.geometry.y + 40, 100, 100);
    let before_t = s.readback(OUT, Some(triple));
    let before_p = s.readback(OUT, Some(pair));
    eprintln!("before: triple {} pair {}", before_t.pixel(50, 50).hex(), before_p.pixel(50, 50).hex());
    // The pointer enters the back window where nothing covers it, and it repaints under the pointer
    // in the covered parts.
    let (px, py) = (f64::from(wb.geometry.x + 20), f64::from(wb.geometry.y + 450));
    for round in 0..6 {
        s.ctl().pointer_move(px + f64::from(round), py);
        s.ctl().wait_idle();
        // Back window: patch inside the regions the others cover (local coordinates).
        let lx = triple.x - wb.geometry.x + 10;
        let ly = triple.y - wb.geometry.y + 10;
        back.send_line(&format!("patch {lx} {ly} 60x60 ffff00"));
        let lx = pair.x - wb.geometry.x + 10;
        let ly = pair.y - wb.geometry.y + 10;
        back.send_line(&format!("patch {lx} {ly} 60x60 ffff00"));
        // What Qt sends with its frames: a zero offset (once a real one too). It is no reason to
        // raise the window (it used to put it on top of the stack, drawn but never activated).
        back.send_line(if round == 3 { "repaint-offset 2 0" } else { "repaint-offset 0 0" });
        mid.send_line(&format!("patch {} {} 60x60 ff00ff", triple.x - wm.geometry.x + 10, triple.y - wm.geometry.y + 10));
        std::thread::sleep(std::time::Duration::from_millis(60));
        s.ctl().wait_idle();
        let t = s.readback(OUT, Some(triple));
        let p = s.readback(OUT, Some(pair));
        let diff_t = t.differences(&before_t, 2, |_, _| false);
        let diff_p = p.differences(&before_p, 2, |_, _| false);
        assert!(diff_t.is_empty(), "round {round}: triple overlap changed: {} px, now {}", diff_t.len(), t.pixel(50, 50).hex());
        assert!(diff_p.is_empty(), "round {round}: pair overlap changed: {} px, now {}", diff_p.len(), p.pixel(50, 50).hex());
    }
    Ok(())
}

scenario! {
    fn hover_keeps_the_stacking_sdr() -> Result<(), Skip> { run(false, &[]) }
}
scenario! {
    fn hover_keeps_the_stacking_hdr() -> Result<(), Skip> { run(true, &[]) }
}
scenario! {
    fn hover_keeps_the_stacking_no_padding() -> Result<(), Skip> { run(false, &[("SKARN_DISABLE_PADDING", "1")]) }
}

scenario! {
    /// Dolphin (Qt) behind an opaque window, the pointer moved over its visible part.
    fn hover_dolphin_stays_behind() -> Result<(), Skip> {
        gate()?;
        if std::env::var_os("HV_DOLPHIN").is_none() {
            return Err(Skip("HV_DOLPHIN is not set".into()));
        }
        let s = session(std::env::var_os("HV_HDR").is_some(), &[])?;
        s.park_pointer();
        let _d = s.spawn_with(
            &["dolphin", "--new-window", "/"],
            &[("QT_QPA_PLATFORM", "wayland"), ("ALSA_CONFIG_PATH", "/dev/null"), ("QT_LOGGING_RULES", "*.debug=false")],
        );
        let wd = s.wait_window(|w| w.app_id.contains("dolphin"));
        std::thread::sleep(std::time::Duration::from_secs(3));
        s.ipc().action(serde_json::json!({ "move-window": { "id": wd.id, "x": 50, "y": 50 } })).unwrap();
        s.ctl().wait_idle();
        let wd = s.wait_window(|w| w.app_id.contains("dolphin"));
        eprintln!("dolphin {:?}", wd.geometry);
        let _front = s.solid_window_with("hv-front", [220, 0, 0], &["--size", "600x400"]);
        s.wait_window(|w| w.app_id == "hv-front" && w.visible);
        let wf = place(&s, "hv-front", wd.geometry.x + 200, wd.geometry.y + 150);
        s.ctl().wait_idle();
        let covered = LogicalRect::new(wf.geometry.x + 20, wf.geometry.y + 20, 400, 250);
        let before = s.readback(OUT, Some(covered));
        for round in 0..60 {
            let x = f64::from(wd.geometry.x + 20 + (round * 13) % 170);
            let y = f64::from(wd.geometry.y + 30 + (round * 29) % 600);
            s.ctl().pointer_move(x, y);
            std::thread::sleep(std::time::Duration::from_millis(80));
            let now = s.readback(OUT, Some(covered));
            let diff = now.differences(&before, 2, |_, _| false);
            assert!(diff.is_empty(), "round {round} at ({x},{y}): {} px of the covered region changed", diff.len());
        }
        Ok(())
    }
}
