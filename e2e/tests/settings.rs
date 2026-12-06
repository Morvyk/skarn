//! Settings changes exercised through a real isolated headless compositor.
use skarn_e2e::*;
use skarn_e2e::testctl::Press;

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
    /// The night light warms what the display shows and nothing that is captured, and the
    /// action turns it off and back on over a moment.
    fn settings_night_light_warms_the_display_only() -> Result<(), Skip> {
        use std::time::Duration;
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60)
            .config("[night_light]\nenabled = true\nschedule = \"always\"\ntemperature = 3000\n")
            .start()?;
        let _client = s.solid_window("night", [200, 200, 200]);
        let window = s.wait_window(|w| w.app_id == "night" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let x = window.geometry.x + window.geometry.width / 2;
        let y = window.geometry.y + window.geometry.height / 2;
        let shown = || s.readback("TEST", Some(LogicalRect::new(x, y, 1, 1))).pixel(0, 0);
        // sRGB primaries at 3000 K: red stays, green and blue are multiplied in linear light.
        let warm = |gain: f64| (((200.0_f64 / 255.0).powf(2.2) * gain).powf(1.0 / 2.2) * 255.0).round() as u8;
        let night = Rgb(200, warm(0.5071), warm(0.1554));
        assert!(shown().near(night, 2), "{}", shown().hex());
        // A capture is of the picture, not of the display.
        let capture = s.still("TEST");
        assert!(capture.pixel(x as u32, y as u32).near(Rgb(200, 200, 200), 1));

        // Off by the action, whatever the schedule says; and it stays off.
        s.ipc().action(serde_json::json!({"night-light": "off"})).unwrap();
        wait_until("the night light to fade out", Duration::from_secs(10), || shown().near(Rgb(200, 200, 200), 1).then_some(()));
        s.wait_idle();
        assert!(shown().near(Rgb(200, 200, 200), 1));
        // And back.
        s.ipc().action(serde_json::json!("night-light")).unwrap();
        wait_until("the night light to fade in", Duration::from_secs(10), || shown().near(night, 2).then_some(()));
        assert!(s.still("TEST").pixel(x as u32, y as u32).near(Rgb(200, 200, 200), 1));
        Ok(())
    }
}

scenario! {
    /// On an HDR output the night light warms SDR content, and stops for as long as real HDR
    /// content is on screen: that content is shown bit for bit as without a night light. Only
    /// `hdr = true` warms it. Skipped when the headless backend does not give an HDR output.
    fn settings_night_light_leaves_hdr_content_exact() -> Result<(), Skip> {
        use std::time::Duration;
        gate()?;
        const NIGHT: &str = "[night_light]\nenabled = true\nschedule = \"always\"\ntemperature = 3000\nhdr = false\n";
        let config = format!("{NIGHT}\n[outputs.TEST]\nhdr = \"on\"\n");
        let s = SessionBuilder::new().no_outputs().hdr_output("TEST", 1024, 768, 60).config(&config).start()?;
        let path = s.dirs().path().join("night.png");
        let at = |x: i32, y: i32| {
            s.ctl().readback("TEST", &path, Some(LogicalRect::new(x, y, 1, 1)));
            Image::load(&path).unwrap_or_else(|err| panic!("{err}")).samples(0, 0)
        };
        let encoding = s.ctl().readback("TEST", &path, Some(LogicalRect::new(0, 0, 8, 8))).encoding;
        if encoding != "pq16" {
            return Err(skarn_e2e::tools::skip(format!("the headless output is {encoding}, not an HDR (PQ) one")));
        }
        let turn = |state: &str| s.ipc().action(serde_json::json!({"night-light": state})).unwrap();
        let settled = |what: &str, x: i32, y: i32, want: &dyn Fn([u16; 3]) -> bool| {
            wait_until(what, Duration::from_secs(10), || Some(at(x, y)).filter(|px| want(*px)));
            s.wait_idle();
            at(x, y)
        };

        // SDR content alone: warm, and plain without the night light.
        let _sdr = s.solid_window_with("sdr", [200, 200, 200], &["--size", "300x200"]);
        let sdr = s.wait_window(|w| w.app_id == "sdr" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let (sx, sy) = (sdr.geometry.x + 20, sdr.geometry.y + 20);
        let warm = at(sx, sy);
        assert!(warm[2] < warm[1] && warm[1] < warm[0], "the night light is on: {warm:?}");
        turn("off");
        let plain = settled("the night light to fade out", sx, sy, &|px| px[0].abs_diff(px[2]) <= 64);
        assert!(plain[0].abs_diff(warm[0]) <= 64, "red stays: {plain:?} {warm:?}");
        assert!(plain[2] > warm[2] + 2000, "{plain:?} {warm:?}");
        turn("on");
        assert_eq!(settled("the night light to fade in", sx, sy, &|px| px == warm), warm);

        // Real HDR content next to it: the night light stops on the output.
        let pq = s.spawn(&["e2e-pq-window", "--app-id", "hdr", "--size", "300x200", "--nits", "400"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let hdr = s.wait_window(|w| w.app_id == "hdr" && w.visible);
        // Apart, so that each is seen whole.
        s.ipc().action(serde_json::json!({"move-window": {"id": sdr.id, "x": 40, "y": 60}})).unwrap();
        s.ipc().action(serde_json::json!({"move-window": {"id": hdr.id, "x": 500, "y": 60}})).unwrap();
        let sdr = s.wait_window(|w| w.app_id == "sdr" && w.geometry.x == 40);
        let hdr = s.wait_window(|w| w.app_id == "hdr" && w.geometry.x == 500);
        s.park_pointer();
        s.wait_idle();
        let (sx, sy) = (sdr.geometry.x + 20, sdr.geometry.y + 20);
        let (hx, hy) = (hdr.geometry.x + 150, hdr.geometry.y + 100);
        assert_eq!(settled("the night light to stop for HDR content", sx, sy, &|px| px == plain), plain);
        let exact = at(hx, hy);
        assert!(exact[0] == exact[1] && exact[1] == exact[2], "the HDR grey is grey: {exact:?}");
        // (400 cd/m², as near as the client's 8-bit PQ codes come to it.)
        assert!((image::pq_to_nits(f64::from(exact[0]) / 65535.0) - 400.0).abs() < 15.0, "{exact:?}");
        // On or off, the HDR content is the same, every bit.
        turn("off");
        s.wait_idle();
        assert_eq!(at(hx, hy), exact);
        assert_eq!(at(sx, sy), plain);
        turn("on");
        s.wait_idle();
        assert_eq!(at(hx, hy), exact);
        assert_eq!(at(sx, sy), plain);

        // `hdr = true` warms it like everything else.
        let file = std::fs::read_to_string(s.config_path()).unwrap();
        assert!(file.contains("hdr = false"));
        std::fs::write(s.config_path(), file.replace("hdr = false", "hdr = true")).unwrap();
        s.ipc().action(serde_json::json!("reload-config")).unwrap();
        let warmed = settled("the night light over HDR content", hx, hy, &|px| px[2] + 2000 < exact[2]);
        assert!(warmed[0].abs_diff(exact[0]) <= 64 && warmed[1] < exact[1], "{warmed:?} {exact:?}");
        assert_eq!(settled("the night light over SDR content again", sx, sy, &|px| px == warm), warm);

        // Back to the default: exact again.
        std::fs::write(s.config_path(), file).unwrap();
        s.ipc().action(serde_json::json!("reload-config")).unwrap();
        assert_eq!(settled("the HDR content to be exact again", hx, hy, &|px| px == exact), exact);
        // And when the HDR content goes, the night light is back.
        drop(pq);
        assert_eq!(settled("the night light to come back", sx, sy, &|px| px == warm), warm);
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

scenario! {
    /// Keep is complete only after the exact candidate reloads and real resized HDR targets
    /// reach the approved state; a disabled connector remains discoverable and can be enabled.
    fn settings_keep_reloads_candidate_and_reconfigures_targets() -> Result<(), Skip> {
        use skarn_ipc::request::*;
        use skarn_ipc::action::ConfigureOutput;
        use sha2::{Digest, Sha256};
        use std::time::Duration;
        gate()?;
        let s = SessionBuilder::new().no_outputs().hdr_output("TEST", 1024, 768, 60)
            .output_modes("TEST", &["800x600@59.940", "1024x768@120"])
            .output("SECOND", 800, 600, 60)
            .config("[outputs.TEST]\nhdr = \"off\"\n[outputs.SECOND]\nenabled = false\n")
            .start()?;
        let snapshot = s.ipc().call(&OutputSettingsParams {}).unwrap();
        assert_eq!(snapshot.outputs.len(), 2);
        assert!(snapshot.outputs[1].current.is_none());
        assert_eq!(snapshot.outputs[0].modes.len(), 3);
        let original = std::fs::read_to_string(s.config_path()).unwrap();
        let mut config: toml::Table = toml::from_str(&original).unwrap();
        let target = config.get_mut("outputs").unwrap().as_table_mut().unwrap().get_mut("TEST").unwrap().as_table_mut().unwrap();
        target.insert("scale".into(), toml::Value::Float(1.25));
        target.insert("mode".into(), toml::Value::String("800x600@59.940".into()));
        target.insert("hdr".into(), toml::Value::String("on".into()));
        target.insert("brightness".into(), toml::Value::Float(0.8));
        let candidate = toml::to_string(&config).unwrap();
        let preview = s.ipc().call(&PreviewOutputsParams {
            outputs: vec![ConfigureOutput { output: "TEST".into(), mode: Some("800x600@59.940".into()), scale: Some(1.25), hdr: Some("on".into()), brightness: Some(0.8), reset: true, ..Default::default() }],
            revision: snapshot.revision, config_reloads: snapshot.config_reloads,
            candidate_sha256: format!("{:x}", Sha256::digest(candidate.as_bytes())),
        }).unwrap();
        let output = &s.ipc().outputs()[0];
        assert_eq!(output.mode.unwrap().width, 800);
        assert_eq!(output.mode.unwrap().refresh_mhz, 59940);
        assert!(output.hdr.active);
        assert_eq!(output.logical.width, 640);
        assert_eq!(std::fs::read_to_string(s.config_path()).unwrap(), original);
        s.ipc().call(&KeepOutputPreviewParams { lease: preview.lease }).unwrap();
        assert!(s.ipc().call(&KeepOutputPreviewParams { lease: preview.lease }).is_err(), "Keep cannot extend the handoff");
        let temp = s.config_path().with_extension("candidate");
        std::fs::write(&temp, candidate).unwrap();
        std::fs::rename(&temp, s.config_path()).unwrap();
        s.ipc().action(serde_json::json!("reload-config")).unwrap();
        wait_until("confirmed candidate is kept", Duration::from_secs(5), || {
            let status = s.ipc().call(&OutputPreviewStatusParams { lease: preview.lease }).unwrap();
            (status.state == "kept").then_some(())
        });
        let output = &s.ipc().outputs()[0];
        assert!(!output.overridden);
        assert_eq!(output.scale, 1.25);
        assert!(output.hdr.active);
        s.ipc().action(serde_json::json!({"configure-output": {"output": "SECOND", "enabled": true}})).unwrap();
        assert_eq!(s.ipc().outputs().len(), 2);
        s.ipc().action(serde_json::json!({"configure-output": {"output": "TEST", "enabled": false}})).unwrap();
        assert_eq!(s.ipc().outputs().len(), 1);
        assert!(s.ipc().action(serde_json::json!({"configure-output": {"output": "SECOND", "enabled": false}})).is_err());
        Ok(())
    }
}

scenario! {
    /// Identify is visible on every output, never enters a capture and needs no panel or focus.
    fn settings_identify_is_a_temporary_nonmodal_overlay() -> Result<(), Skip> {
        use skarn_ipc::request::*;
        use std::time::Duration;
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("A", 800, 600, 60).output("B", 800, 600, 60).start()?;
        s.park_pointer(); s.wait_idle();
        let focus = s.ipc().call(&FocusParams {}).unwrap();
        let baseline_a = s.readback("A", None);
        let baseline_b = s.readback("B", None);
        let capture_a = s.still("A");
        s.ipc().call(&IdentifyOutputsParams {}).unwrap();
        s.wait_idle();
        assert_ne!(s.readback("A", None), baseline_a);
        assert_ne!(s.readback("B", None), baseline_b);
        assert_eq!(s.still("A"), capture_a);
        assert_eq!(s.ipc().call(&FocusParams {}).unwrap(), focus);
        wait_until("identify labels expire", Duration::from_secs(5), || (s.readback("A", None) == baseline_a).then_some(()));
        assert_eq!(s.readback("B", None), baseline_b);
        Ok(())
    }
}

scenario! {
    /// A new external config wins over a trial, and a later hotplug cancels another trial
    /// without restoring the obsolete file configuration.
    fn settings_preview_external_reload_and_hotplug() -> Result<(), Skip> {
        use skarn_ipc::request::*;
        use skarn_ipc::action::ConfigureOutput;
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("A", 1024, 768, 60).output("B", 1024, 768, 60).start()?;
        let begin = |scale| {
            let snapshot = s.ipc().call(&OutputSettingsParams {}).unwrap();
            s.ipc().call(&PreviewOutputsParams { outputs: vec![ConfigureOutput { output: "A".into(), scale: Some(scale), reset: true, ..Default::default() }], revision: snapshot.revision, config_reloads: snapshot.config_reloads, candidate_sha256: "0".repeat(64) }).unwrap()
        };
        let trial = begin(2.0);
        let source = std::fs::read_to_string(s.config_path()).unwrap();
        let mut config: toml::Table = toml::from_str(&source).unwrap();
        let outputs = config.entry("outputs").or_insert_with(|| toml::Value::Table(Default::default())).as_table_mut().unwrap();
        let a = outputs.entry("A").or_insert_with(|| toml::Value::Table(Default::default())).as_table_mut().unwrap();
        a.insert("scale".into(), toml::Value::Float(1.25));
        std::fs::write(s.config_path(), toml::to_string(&config).unwrap()).unwrap();
        s.ipc().action(serde_json::json!("reload-config")).unwrap();
        assert_eq!(s.ipc().call(&OutputPreviewStatusParams { lease: trial.lease }).unwrap().state, "superseded");
        assert_eq!(s.ipc().outputs()[0].scale, 1.25);
        let trial = begin(1.5);
        s.ctl().output_remove("B");
        let status = s.ipc().call(&OutputPreviewStatusParams { lease: trial.lease }).unwrap();
        assert_eq!(status.state, "reverted");
        assert_eq!(s.ipc().outputs()[0].scale, 1.25);
        Ok(())
    }
}

scenario! {
    /// Capture owns physical input before config shortcuts, reports modifiers only to its
    /// connection, and suppresses both halves of keyboard and mouse chords.
    fn settings_capture_chords_and_release_bindings() -> Result<(), Skip> {
        use skarn_ipc::{Client as IpcClient, Event};
        use skarn_ipc::request::*;
        use std::{sync::mpsc, time::Duration};
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("TEST", 1024, 768, 60)
            .bind("Super+L", r#"{ configure-output = { output = "TEST", brightness = 0.6 }, on = "release" }"#).start()?;
        let client = s.solid_window("capture-target", [60, 80, 100]);
        s.wait_window(|w| w.app_id == "capture-target" && w.focused);
        let capture = |chord: &str| {
            let path = s.ipc().path().to_owned();
            let (tx, rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut client = IpcClient::connect_with(&path, "capture-test", Some(Duration::from_secs(12))).unwrap();
                let mut progress = Vec::new();
                let reply = client.call_with_events(&CaptureChordParams {}, |event| {
                    if let Event::ChordCaptureProgress { modifiers } = event { progress.push(modifiers); let _ = tx.send(()); }
                }).unwrap();
                (reply, progress)
            });
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(s.ipc().call(&CaptureChordParams {}).is_err(), "another capture cannot take the seat");
            if chord == "Super+MouseLeft" {
                s.ctl().pointer_button(0x110, Press::Tap); // A bare click keeps capturing.
                s.ctl().key(125, Press::Pressed);
                s.ctl().pointer_button(0x110, Press::Tap);
                s.ctl().key(125, Press::Released);
            } else { s.ctl().chord(chord, Press::Tap); }
            worker.join().unwrap()
        };
        let (reply, progress) = capture("Super+L");
        assert_eq!(reply.chord.as_deref(), Some("Super+l"));
        assert!(progress.iter().any(|mods| mods == "Super"));
        assert_eq!(s.ipc().outputs()[0].brightness, 1.0);
        let (reply, _) = capture("Alt+Tab");
        assert_eq!(reply.chord.as_deref(), Some("Alt+Tab"));
        let (reply, _) = capture("XF86AudioRaiseVolume");
        assert_eq!(reply.chord.as_deref(), Some("XF86AudioRaiseVolume"));
        assert_eq!(capture("Super+MouseLeft").0.chord.as_deref(), Some("Super+MouseLeft"));
        assert!(capture("BackSpace").0.clear);
        assert_eq!(capture("Escape").0.reason, "cancelled");
        s.wait_idle();
        assert!(!client.json_lines().iter().any(|event| event["event"] == "key"), "captured presses and releases stay out of the client");

        // A release bind remembers the matching press, even if its modifiers came up first.
        s.ctl().key(125, Press::Pressed);
        s.ctl().key(38, Press::Pressed);
        assert_eq!(s.ipc().outputs()[0].brightness, 1.0);
        s.ctl().key(125, Press::Released);
        s.ctl().key(38, Press::Released);
        assert_eq!(s.ipc().outputs()[0].brightness, 0.6);
        let binds = s.ipc().call(&BindsParams::default()).unwrap().binds;
        let bind = binds.iter().find(|b| b.chord == "Super+l").unwrap();
        assert_eq!(bind.origin, "config");
        assert_eq!(bind.on, Some(skarn_ipc::model::BindOn::Release));
        assert!(bind.value.as_ref().unwrap().to_value()["on"] == "release");
        Ok(())
    }

    /// A dead capture owner relinquishes the seat; a timeout is also a terminal cancellation.
    fn settings_capture_disconnect_and_timeout() -> Result<(), Skip> {
        use skarn_ipc::{Client as IpcClient, Event};
        use skarn_ipc::request::*;
        use std::{os::fd::AsFd, sync::mpsc, time::Duration};
        gate()?;
        let s = SessionBuilder::new().start()?;
        let path = s.ipc().path().to_owned();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut client = IpcClient::connect_with(&path, "capture-cancel", Some(Duration::from_secs(12))).unwrap();
            let cancel = client.as_fd().try_clone_to_owned().unwrap();
            let mut cancel = Some(cancel);
            client.call_with_events(&CaptureChordParams {}, |event| if matches!(event, Event::ChordCaptureProgress { .. }) {
                if let Some(cancel) = cancel.take() { tx.send(cancel).unwrap(); }
            })
        });
        let cancel = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        rustix::net::shutdown(&cancel, rustix::net::Shutdown::Both).unwrap();
        assert!(worker.join().unwrap().is_err());
        drop(cancel);
        // Sync on a separate connection ensures the closed owner's requests have drained.
        s.ipc().call(&SyncParams {}).unwrap();
        let path = s.ipc().path().to_owned();
        let mut client = IpcClient::connect_with(&path, "capture-timeout", Some(Duration::from_secs(12))).unwrap();
        let reply = client.call(&CaptureChordParams {}).unwrap();
        assert_eq!(reply.reason, "timed out");
        assert!(!client.call(&SessionParams {}).unwrap().session.locked);
        Ok(())
    }
}

scenario! {
    /// The windows of an output follow a change of its size, here of its scale: 1.5 to 3 makes a
    /// logical 2560 x 1440 one of 1280 x 720. A window snapped to the left half is the left half
    /// of what there is now. A window wholly off the smaller screen is centred on it; one left
    /// with a corner of itself in the screen's far corner is moved inside (it was left there,
    /// a 30 x 30 sliver); one with enough of itself still on the screen stays where it was put.
    fn settings_windows_follow_a_changed_output() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let out = "HEADLESS-1";
        let frame = |s: &Session, name: &str| {
            let window = s.wait_window(|w| w.app_id == name);
            (window.frame.x, window.frame.y, window.frame.width, window.frame.height)
        };
        let mut clients = Vec::new();
        for (name, at) in [("far", (2000, 1000)), ("edge", (1250, 690)), ("mid", (900, 500))] {
            clients.push(s.solid_window_with(name, [0, 0, 255], &["--size", "500x400"]));
            let window = s.wait_window(|w| w.app_id == name && w.visible);
            s.ipc()
                .action(serde_json::json!({ "move-window": { "id": window.id, "x": at.0, "y": at.1 } }))
                .expect("move-window");
        }
        clients.push(s.solid_window_with("half", [0, 255, 0], &["--size", "500x400"]));
        let half = s.wait_window(|w| w.app_id == "half" && w.visible);
        s.ipc()
            .action(serde_json::json!({ "snap-window": { "target": "left", "id": half.id } }))
            .expect("snap-window");
        wait_until("the snap", PATIENCE, || (frame(&s, "half") == (0, 0, 1280, 1440)).then_some(()));
        s.wait_idle();
        let (_, _, wide, tall) = frame(&s, "mid");

        s.ipc()
            .action(serde_json::json!({ "configure-output": { "output": out, "scale": 3.0 } }))
            .expect("configure-output");
        wait_until("the snapped window to follow", PATIENCE, || {
            (frame(&s, "half") == (0, 0, 640, 720)).then_some(())
        });
        let logical = s.ipc().outputs()[0].logical;
        assert_eq!((logical.width, logical.height), (1280, 720));
        let inside = |(x, y, w, h): (i32, i32, i32, i32)| x >= 0 && y >= 0 && x + w <= 1280 && y + h <= 720;
        let far = frame(&s, "far");
        assert!(inside(far), "the window off the screen is on it again: {far:?}");
        let edge = frame(&s, "edge");
        assert_eq!(edge, (1280 - wide, 720 - tall, wide, tall), "the sliver in the corner is moved inside");
        assert_eq!(frame(&s, "mid"), (900, 500, wide, tall), "what can be reached stays");

        // Back: the half is a half of the larger screen again, and nothing else moves.
        s.ipc()
            .action(serde_json::json!({ "configure-output": { "output": out, "scale": 1.5 } }))
            .expect("configure-output");
        wait_until("the snapped window to follow", PATIENCE, || {
            (frame(&s, "half") == (0, 0, 1280, 1440)).then_some(())
        });
        assert_eq!((frame(&s, "far"), frame(&s, "edge")), (far, edge));
        assert_eq!(frame(&s, "mid"), (900, 500, wide, tall));
        Ok(())
    }
}
