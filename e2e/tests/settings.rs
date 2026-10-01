//! Settings changes exercised through a real isolated headless compositor.
use skarn_e2e::*;

scenario! {
    /// Display dimming includes the final scene, while a native still stays undimmed.
    fn settings_software_brightness_preserves_capture() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60)
            .config("[outputs.TEST]\nbrightness = 0.5\n")
            .start()?;
        let _client = s.solid_window("brightness", [200, 120, 60]);
        let window = s.wait_window(|w| w.app_id == "brightness" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let output = &s.ipc().outputs()[0];
        assert_eq!(output.brightness, 0.5);
        let x = window.geometry.x + window.geometry.width / 2;
        let y = window.geometry.y + window.geometry.height / 2;
        let display = s.readback("TEST", Some(LogicalRect::new(x, y, 1, 1)));
        let dim = |v: f64| ((v / 255.0).powf(2.2) * 0.5).powf(1.0 / 2.2) * 255.0;
        assert!(display.pixel(0, 0).near(Rgb(dim(200.0).round() as u8, dim(120.0).round() as u8, dim(60.0).round() as u8), 2), "{}", display.describe());
        let capture = s.still("TEST");
        assert!(capture.pixel(x as u32, y as u32).near(Rgb(200, 120, 60), 1));
        Ok(())
    }
}

scenario! {
    /// The server owns the lease: a crashed client restores an existing override, while Keep
    /// alone never persists a trial and a matching confirmed reload finishes it.
    fn settings_output_preview_survives_client_failure() -> Result<(), Skip> {
        use skarn_ipc::{Client, ErrorCode};
        use skarn_ipc::request::*;
        use skarn_ipc::action::ConfigureOutput;
        use std::time::Duration;
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60).start()?;
        s.ipc().action(serde_json::json!({"configure-output": {"output": "TEST", "scale": 1.25}})).unwrap();
        let original = std::fs::read(s.config_path()).unwrap();
        let mut editor = Client::connect_with(s.ipc().path(), "settings-lease-test", Some(Duration::from_secs(5))).unwrap();
        let snapshot = editor.call(&OutputSettingsParams {}).unwrap();
        let request = PreviewOutputsParams {
            outputs: vec![ConfigureOutput { output: "TEST".into(), scale: Some(1.5), transform: Some("90".into()), brightness: Some(0.7), reset: true, ..Default::default() }],
            revision: snapshot.revision, config_reloads: snapshot.config_reloads, candidate_sha256: "0".repeat(64),
        };
        let preview = editor.call(&request).unwrap();
        assert_eq!(preview.state, "previewing");
        assert!(preview.remaining_ms > 14000 && preview.remaining_ms <= 15000);
        let output = &s.ipc().outputs()[0];
        assert_eq!(output.scale, 1.5);
        assert_eq!(output.transform, "90");
        assert_eq!(output.logical.width, 512);
        assert_eq!(output.logical.height, 683);
        assert_eq!(output.brightness, 0.7);
        let busy = s.ipc().action(serde_json::json!({"configure-output": {"output": "TEST", "scale": 2.0}})).unwrap_err();
        assert_eq!(busy.code(), Some(ErrorCode::Busy));
        assert!(s.ipc().call(&KeepOutputPreviewParams { lease: preview.lease }).is_err(), "another connection cannot keep a trial");
        drop(editor);
        wait_until("previous output override restored after disconnect", Duration::from_secs(5), || {
            let output = &s.ipc().outputs()[0];
            (output.scale == 1.25 && output.transform == "normal" && output.brightness == 1.0).then_some(())
        });
        assert!(s.ipc().outputs()[0].overridden);
        assert_eq!(std::fs::read(s.config_path()).unwrap(), original);
        let status = s.ipc().call(&OutputPreviewStatusParams { lease: preview.lease }).unwrap();
        assert_eq!(status.state, "reverted");
        assert!(status.message.contains("closed"));
        Ok(())
    }

    /// Without any client action, the monotonic server deadline restores the file's state.
    fn settings_output_preview_timeout_and_stale_revision() -> Result<(), Skip> {
        use skarn_ipc::request::*;
        use skarn_ipc::action::ConfigureOutput;
        use std::time::{Duration, Instant};
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60).start()?;
        let snapshot = s.ipc().call(&OutputSettingsParams {}).unwrap();
        let mut request = PreviewOutputsParams { outputs: vec![ConfigureOutput { output: "TEST".into(), scale: Some(2.0), reset: true, ..Default::default() }], revision: "stale".into(), config_reloads: snapshot.config_reloads, candidate_sha256: "f".repeat(64) };
        assert!(s.ipc().call(&request).is_err());
        assert_eq!(s.ipc().outputs()[0].scale, 1.0);
        request.revision = snapshot.revision;
        let start = Instant::now();
        let reply = s.ipc().call(&request).unwrap();
        wait_until("server timeout reverts the preview", Duration::from_secs(20), || {
            (s.ipc().outputs()[0].scale == 1.0).then_some(())
        });
        assert!(start.elapsed() >= Duration::from_secs(14));
        assert!(!s.ipc().outputs()[0].overridden);
        assert!(s.ipc().call(&KeepOutputPreviewParams { lease: reply.lease }).is_err());
        Ok(())
    }
}
