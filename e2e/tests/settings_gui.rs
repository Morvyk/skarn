//! The actual iced application, a Wayland client of a private headless Skarn. No settings
//! messages are injected: changes below are driven through the client's rendered widgets.
use skarn_e2e::*;
use std::time::Duration;

fn screenshot(s: &Session, name: &str) {
    if let Ok(directory) = std::env::var("SKARN_SETTINGS_SCREENSHOTS") {
        let directory = std::path::Path::new(&directory);
        std::fs::create_dir_all(directory).unwrap();
        let window = s
            .ipc()
            .windows()
            .into_iter()
            .find(|w| w.app_id == "skarn-settings")
            .unwrap();
        s.park_pointer();
        s.wait_idle();
        s.readback(
            "TEST",
            Some(LogicalRect::new(
                window.frame.x,
                window.frame.y,
                window.frame.width,
                window.frame.height,
            )),
        )
        .save(&directory.join(format!("{name}.png")))
        .unwrap();
    }
}
fn click(s: &Session, x: f64, y: f64) {
    let window = s
        .ipc()
        .windows()
        .into_iter()
        .find(|w| w.app_id == "skarn-settings")
        .unwrap();
    s.ctl().click(
        f64::from(window.geometry.x) + x,
        f64::from(window.geometry.y) + y,
    );
}
/// Scrolls the page back to its top without clicking anything on it.
fn scroll_top(s: &Session) {
    let window = s.ipc().windows().into_iter().find(|w| w.app_id == "skarn-settings").unwrap();
    s.ctl().pointer_move(f64::from(window.geometry.x) + 1080., f64::from(window.geometry.y) + 300.);
    s.ctl().axis(-10000., 0., None);
}
scenario! {
    fn settings_gui_edits_a_real_file_and_live_state() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST",1600,1000,60)
            .config("[input]\naccel_speed = 0.15\n")
            .bind("Super+L", "\"close-window\"")
            .start()?;
        let source = std::fs::read_to_string(s.config_path()).unwrap();
        std::fs::write(s.config_path(), format!("# Settings integration header\n{}", source.replace("accel_speed = 0.15", "accel_speed = 0.15 # preserve this note"))).unwrap();
        let app = s.spawn_with(&["skarn-settings", "--config", s.config_path().to_str().unwrap(), "--socket", s.ipc().path().to_str().unwrap(), "--validator", s.skarn_path().to_str().unwrap()], &[("SKARN_SETTINGS_TRACE_STARTUP","1"), ("SKARN_SETTINGS_LOG", "warn,skarn_settings=debug")]);
        let _window = s.wait_window(|w| w.app_id == "skarn-settings" && w.visible);
        wait_until("settings first frame", Duration::from_secs(10), || app.log().contains("startup: first frame").then_some(()));
        s.wait_idle(); screenshot(&s,"general");
        s.ctl().tap("Ctrl+f"); s.wait_idle(); s.ctl().type_text("input.accel_speed"); s.wait_idle();
        click(&s,955.,130.); s.wait_idle(); s.ctl().tap("Ctrl+a"); s.wait_idle(); s.ctl().type_text("0.45"); s.wait_idle();
        click(&s,1052.,751.);
        wait_until("GUI save reaches the live compositor", Duration::from_secs(10), || {
            let value = s.ipc().call(&skarn_ipc::request::ConfigGetParams {key:Some("input.accel_speed".into())}).unwrap().value;
            (value == serde_json::json!(0.45)).then_some(())
        });
        let saved = std::fs::read_to_string(s.config_path()).unwrap();
        assert!(saved.contains("# Settings integration header"));
        assert!(saved.contains("accel_speed = 0.45 # preserve this note"));
        assert!(s.config_path().with_extension("toml.bak").exists());
        s.ctl().tap("Ctrl+f"); s.wait_idle(); s.ctl().tap("Ctrl+a"); s.wait_idle(); s.ctl().tap("BackSpace"); s.wait_idle();
        click(&s,90.,220.); s.wait_idle();
        click(&s,1030.,88.); s.wait_idle();
        click(&s,1008.,187.);
        wait_until("compositor chord capture ready", Duration::from_secs(5), || app.log().contains("chord capture ready").then_some(()));
        s.ctl().tap("Super+L"); s.wait_idle();
        // A captured close-window chord must leave this application alive.
        assert!(s.ipc().windows().iter().any(|w| w.app_id == "skarn-settings"));
        click(&s,750.,520.); s.ctl().axis(310.,0.,None); s.wait_idle(); screenshot(&s,"hotkey-conflict");
        click(&s,440.,438.); s.wait_idle(); click(&s,1052.,751.);
        wait_until("new shortcut saved after replacing its conflict", Duration::from_secs(10), || {
            s.ipc().call(&skarn_ipc::request::BindsParams::default()).unwrap().binds.into_iter()
                .any(|b| b.chord == "Super+l" && b.action.is_some_and(|a| a.to_value().get("spawn").is_some())).then_some(())
        });
        let saved = std::fs::read_to_string(s.config_path()).unwrap();
        assert!(saved.contains("# preserve this note"));
        click(&s,90.,188.); s.wait_idle();
        scroll_top(&s); s.wait_idle(); screenshot(&s,"monitors");
        click(&s,740.,657.); s.wait_idle(); s.ctl().type_text("0.8"); s.wait_idle(); click(&s,1052.,751.);
        wait_until("display preview applied from GUI", Duration::from_secs(10), || (s.ipc().outputs()[0].scale == 0.8).then_some(()));
        assert!(!std::fs::read_to_string(s.config_path()).unwrap().contains("scale = 0.8"));
        s.wait_idle(); screenshot(&s,"monitor-confirmation");
        click(&s,387.,685.);
        wait_until("kept output is persisted and overrides cleared", Duration::from_secs(10), || {
            let output = &s.ipc().outputs()[0];
            (output.scale == 0.8 && !output.overridden && std::fs::read_to_string(s.config_path()).unwrap().contains("scale = 0.8")).then_some(())
        });
        wait_until("settings acknowledges the completed preview", Duration::from_secs(5), || app.log().contains("output preview finished").then_some(()));
        s.wait_idle();
        // Esc takes the same server-owned revert path as the confirmation bar.
        click(&s,740.,657.); s.wait_idle(); s.ctl().tap("Ctrl+a"); s.wait_idle(); s.ctl().type_text("0.9"); s.wait_idle(); click(&s,1052.,751.);
        wait_until("second GUI display preview", Duration::from_secs(10), || (s.ipc().outputs()[0].scale == 0.9).then_some(()));
        s.ctl().tap("Escape");
        wait_until("Esc restores kept settings without another write", Duration::from_secs(5), || {
            let output = &s.ipc().outputs()[0];
            (output.scale == 0.8 && !output.overridden).then_some(())
        });
        assert!(!std::fs::read_to_string(s.config_path()).unwrap().contains("scale = 0.9"));
        wait_until("settings acknowledges revert", Duration::from_secs(5), || (app.log().matches("output preview finished").count() == 2).then_some(()));
        // Discard the reverted draft before taking the remaining guide screenshots.
        click(&s,955.,751.); s.wait_idle();
        for (page, y) in [("appearance",252.), ("effects",284.), ("advanced",508.)] {
            click(&s,90.,y); s.wait_idle();
            let window = s.ipc().windows().into_iter().find(|w| w.app_id == "skarn-settings").unwrap();
            s.ctl().pointer_move(f64::from(window.geometry.x)+1080., f64::from(window.geometry.y)+300.);
            s.ctl().axis(-10000.,0.,None); s.wait_idle(); screenshot(&s,page);
        }
        Ok(())
    }
}
