//! The headless backend and the harness itself (04 §4.7, "Headless and harness"): HL-1…HL-6
//! and HL-8 (S1.TEST.6), HL-7 (S1.TEST.5); then the harness's own checks of its clients,
//! probes, fake services and Quickshell mechanics, which later scenarios rely on.
//!
//! Every scenario begins with `gate()?` (contract A32): without `SKARN_E2E=1` it passes at once.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use skarn_e2e::dirs::{Env, NEVER};
use skarn_e2e::image::pq_to_nits;
use skarn_e2e::session::environ;
use skarn_e2e::testctl::{BTN_LEFT, Press};
use skarn_e2e::*;

/// The globals every headless Skarn offers (`src/state.rs`, `init_render_globals`), as
/// `wayland-info` names them.
const GLOBALS: &[&str] = &[
    "wl_compositor",
    "wl_subcompositor",
    "wl_shm",
    "wl_seat",
    "wl_data_device_manager",
    "xdg_wm_base",
    "zxdg_decoration_manager_v1",
    "zwlr_layer_shell_v1",
    "zxdg_output_manager_v1",
    "wp_presentation",
    "wp_viewporter",
    "wp_fractional_scale_manager_v1",
    "wp_cursor_shape_manager_v1",
    "wp_security_context_manager_v1",
    "zwp_relative_pointer_manager_v1",
    "zwp_pointer_gestures_v1",
    "zwp_text_input_manager_v3",
    "zwp_input_method_manager_v2",
    "zwp_tablet_manager_v2",
    "zwlr_gamma_control_manager_v1",
    "zwlr_output_manager_v1",
    "wp_tearing_control_manager_v1",
    "zwp_pointer_constraints_v1",
    "zwp_primary_selection_device_manager_v1",
    "ext_data_control_manager_v1",
    "zwlr_data_control_manager_v1",
    "wp_color_manager_v1",
    "xdg_toplevel_icon_manager_v1",
    "ext_foreign_toplevel_list_v1",
    "ext_output_image_capture_source_manager_v1",
    "ext_foreign_toplevel_image_capture_source_manager_v1",
    "ext_image_copy_capture_manager_v1",
    "zwlr_screencopy_manager_v1",
    "zxdg_exporter_v2",
    "zxdg_importer_v2",
    "zwp_linux_dmabuf_v1",
];

/// The rectangle `inset` logical pixels inside a window's client area, output-local.
fn inside(window: &Window, output: &Output, inset: i32) -> LogicalRect {
    LogicalRect::new(
        window.geometry.x - output.logical.x + inset,
        window.geometry.y - output.logical.y + inset,
        window.geometry.width - 2 * inset,
        window.geometry.height - 2 * inset,
    )
}

fn output<'a>(outputs: &'a [Output], name: &str) -> &'a Output {
    outputs
        .iter()
        .find(|o| o.name == name)
        .unwrap_or_else(|| panic!("no output {name}"))
}

scenario! {
    /// HL-1: two outputs; the ready line, the globals (dma-buf with feedback), both `wl_output`s.
    fn hl1_two_outputs_and_their_globals() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("wayland-info")?;
        let s = SessionBuilder::new().output("HEADLESS-2", 1920, 1080, 60).start()?;

        let ready = s.ready_line();
        assert_eq!(ready["outputs"], json!(["HEADLESS-1", "HEADLESS-2"]), "{ready}");
        assert_eq!(ready["pid"], json!(s.pid()));
        assert!(ready["wayland_display"].as_str().is_some_and(|d| d.starts_with("wayland-")));
        assert!(ready["test_socket"].is_string() && ready["ipc_socket"].is_string(), "{ready}");

        let mut info = s.spawn(&["wayland-info"]);
        let status = info.wait_exit(PATIENCE).expect("wayland-info did not finish");
        assert!(status.success(), "{}", info.log());
        let text = info.log();
        let offered: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("interface: '"))
            .filter_map(|rest| rest.split('\'').next())
            .collect();
        for global in GLOBALS {
            assert!(offered.contains(global), "{global} is not offered:\n{text}");
        }
        assert_eq!(offered.iter().filter(|g| **g == "wl_output").count(), 2, "{text}");
        assert!(text.contains("main device:"), "the dma-buf global has no default feedback:\n{text}");
        for name in ["HEADLESS-1", "HEADLESS-2"] {
            assert!(text.contains(&format!("name: '{name}'")), "no wl_output named {name}:\n{text}");
        }

        // Laid out left to right, the first at scale 1.5.
        let outputs = s.ipc().outputs();
        let (a, b) = (output(&outputs, "HEADLESS-1"), output(&outputs, "HEADLESS-2"));
        assert_eq!((a.logical.x, a.logical.y, a.logical.width, a.logical.height), (0, 0, 2560, 1440));
        assert_eq!(a.scale, 1.5);
        assert_eq!((b.logical.x, b.logical.y, b.logical.width, b.logical.height), (2560, 0, 1920, 1080));
        Ok(())
    }
}

scenario! {
    /// HL-2: a solid shm client reads back bit-exact, centred on the output.
    fn hl2_solid_client_reads_back_bit_exact() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _red = s.solid_window("red", [255, 0, 0]);
        let window = s.wait_window(|w| w.app_id == "red" && w.visible);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        assert_eq!(window.output.as_deref(), Some("HEADLESS-1"));
        assert_eq!((window.geometry.width, window.geometry.height), (640, 480));
        let area = out.work_area;
        let centre_x = 2 * (window.geometry.x - area.x) + window.geometry.width - area.width;
        let centre_y = 2 * (window.geometry.y - area.y) + window.geometry.height - area.height;
        assert!(centre_x.abs() <= 2 && centre_y.abs() <= 2, "not centred: {:?} in {area:?}", window.geometry);

        s.park_pointer();
        s.wait_idle();
        let pixels = s.readback("HEADLESS-1", Some(inside(&window, out, 4)));
        assert!(pixels.all_near(Rgb(255, 0, 0), 0), "{}", pixels.describe());
        // 632x472 logical at scale 1.5.
        assert_eq!((pixels.width, pixels.height), (948, 708));
        Ok(())
    }
}

scenario! {
    /// HL-3: an idle session renders nothing; one commit renders exactly one frame.
    fn hl3_idle_renders_nothing_and_a_commit_one_frame() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let mut window = s.solid_window("idle", [0, 128, 0]);
        s.wait_window(|w| w.app_id == "idle" && w.visible);
        s.park_pointer();
        s.wait_idle();

        let before = s.ctl().frame_counters("HEADLESS-1");
        // The one sleep of the suite: "nothing happens for a second" has no event to wait for.
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(s.ctl().frame_counters("HEADLESS-1"), before, "an idle output rendered");

        window.send_line("colour 0000ff");
        window.wait_json(|line| line["event"] == "configure");
        s.ctl().wait_idle();
        let after = s.ctl().frame_counters("HEADLESS-1");
        assert_eq!(after.rendered, before.rendered + 1, "{before:?} → {after:?}");
        assert_eq!(after.presented, before.presented + 1, "{before:?} → {after:?}");
        let window = s.wait_window(|w| w.app_id == "idle");
        let outputs = s.ipc().outputs();
        let pixels = s.readback("HEADLESS-1", Some(inside(&window, output(&outputs, "HEADLESS-1"), 4)));
        assert!(pixels.all_near(Rgb(0, 0, 255), 0), "{}", pixels.describe());
        Ok(())
    }
}

scenario! {
    /// HL-4: `output-add` and `output-remove`: the global comes and goes, a layer surface on the
    /// removed output is closed, a window on it moves to the remaining output.
    fn hl4_outputs_come_and_go() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let outputs = |s: &Session| {
            probes::run(s, &["outputs"], PATIENCE)[0]["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(outputs(&s), ["HEADLESS-1"]);

        let added = s.ctl().output_add("HEADLESS-2", 1920, 1080, 60, false);
        assert_eq!(added, json!({ "output": "HEADLESS-2", "enabled": true }));
        assert_eq!(outputs(&s), ["HEADLESS-1", "HEADLESS-2"]);
        let err = s
            .ctl()
            .request("output-add", json!({ "name": "HEADLESS-2", "width": 800, "height": 600 }))
            .unwrap_err();
        assert_eq!(err.code, "output-exists");

        let layer = probes::spawn(&s, &["layer", "--output", "HEADLESS-2", "--namespace", "hl4"]);
        layer.wait_json(|line| line["event"] == "configured");
        let _window = s.solid_window("wanderer", [255, 255, 0]);
        let window = s.wait_window(|w| w.app_id == "wanderer");
        s.ipc()
            .action(json!({ "move-window-to-output": { "output": "HEADLESS-2", "id": window.id } }))
            .expect("move-window-to-output failed");
        s.wait_window(|w| w.app_id == "wanderer" && w.output.as_deref() == Some("HEADLESS-2"));

        s.ctl().output_remove("HEADLESS-2");
        layer.wait_json(|line| line["event"] == "closed");
        assert_eq!(outputs(&s), ["HEADLESS-1"]);
        let moved = s.wait_window(|w| w.app_id == "wanderer" && w.output.as_deref() == Some("HEADLESS-1"));
        let area = output(&s.ipc().outputs(), "HEADLESS-1").logical;
        assert!(
            moved.geometry.x >= area.x && moved.geometry.x < area.x + area.width,
            "the window is not on HEADLESS-1: {:?}",
            moved.geometry
        );
        let err = s.ctl().request("output-remove", json!({ "output": "HEADLESS-2" })).unwrap_err();
        assert_eq!(err.code, "no-such-output");
        Ok(())
    }
}

scenario! {
    /// HL-5: test-socket input: a click focuses and raises the lower of two windows, `Super+Q`
    /// (bound here: no default closes a window) closes the focused one, `Ctrl+Alt+F2` switches
    /// nothing and says so.
    fn hl5_synthetic_input() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().bind("Super+Q", r#""close-window""#).start()?;
        let lower = s.solid_window_with("lower", [255, 0, 0], &["--size", "900x700"]);
        let first = s.wait_window(|w| w.app_id == "lower" && w.visible);
        let _upper = s.solid_window_with("upper", [0, 0, 255], &["--size", "300x200"]);
        let upper = s.wait_window(|w| w.app_id == "upper" && w.focused);
        let lower_now = s.wait_window(|w| w.app_id == "lower");
        assert!(upper.stack > lower_now.stack, "the new window is not on top");

        // A point of the lower window outside the upper one.
        let (x, y) = (first.geometry.x + 20, first.geometry.y + 20);
        assert!(x < upper.geometry.x || y < upper.geometry.y);
        s.ctl().pointer_move(f64::from(x), f64::from(y));
        s.ctl().pointer_button(BTN_LEFT, Press::Tap);
        let raised = s.wait_window(|w| w.app_id == "lower" && w.focused);
        let upper_now = s.wait_window(|w| w.app_id == "upper");
        assert!(raised.stack > upper_now.stack, "the clicked window was not raised");
        lower.wait_json(|line| line["event"] == "button" && line["button"] == BTN_LEFT && line["state"] == "pressed");

        s.ctl().tap("Ctrl+Alt+F2");
        s.wait_log("no virtual terminal to switch to");
        assert_eq!(s.ipc().windows().len(), 2);

        s.ctl().tap("Super+Q");
        lower.wait_json(|line| line["event"] == "closed");
        s.ipc().wait_no_window(|w| w.app_id == "lower", PATIENCE);
        assert!(s.ipc().windows().iter().any(|w| w.app_id == "upper"));
        Ok(())
    }
}

scenario! {
    /// HL-6: an ext-image-copy-capture of the output equals the readback, apart from the pointer.
    fn hl6_capture_equals_readback_without_the_pointer() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _window = s.solid_window("captured", [255, 128, 0]);
        s.wait_window(|w| w.app_id == "captured" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let readback = s.readback("HEADLESS-1", None);
        let captured = probes::capture_output(&s, "HEADLESS-1", &s.dirs().path().join("capture.png"));
        assert_eq!((captured.width, captured.height), (3840, 2160));
        assert_eq!((readback.width, readback.height), (3840, 2160));
        // The pointer sits at (0, 0): its image is within 64 logical pixels of the corner.
        let pointer = |x: u32, y: u32| x < 96 && y < 96;
        let differences = readback.differences(&captured, 1, pointer);
        assert!(
            differences.is_empty(),
            "{} pixels differ, the first at {:?}\nreadback: {}\ncapture: {}",
            differences.len(),
            differences.first(),
            readback.describe(),
            captured.describe()
        );
        // And the pointer is in the readback only.
        let corner_readback = readback.crop(0, 0, 96, 96);
        let corner_capture = captured.crop(0, 0, 96, 96);
        assert_ne!(corner_readback, corner_capture, "the readback has no pointer");
        Ok(())
    }
}

scenario! {
    /// HL-6b: wlr-screencopy gives what ext-image-copy-capture gives: the whole output, a region
    /// of it (logical coordinates, at the output's scale), to clients of every version, and a
    /// turned output as its monitor is wired, which clients turn upright themselves.
    fn hl6b_screencopy_equals_the_capture_whole_in_part_and_turned() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().no_outputs().output("SHOT", 800, 600, 60).start()?;
        // Not centred, so that a turned or mirrored picture is not the same picture.
        let _bar = probes::spawn(&s, &["layer", "--output", "SHOT", "--height", "40", "--split", "c02020", "2040c0"]);
        let _window = s.solid_window("copied", [255, 128, 0]);
        s.wait_window(|w| w.app_id == "copied" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let dir = s.dirs().path().to_path_buf();
        let same = |what: &str, got: &Image, want: &Image| {
            assert_eq!((got.width, got.height), (want.width, want.height), "{what}");
            let differences = got.differences(want, 1, |_, _| false);
            assert!(
                differences.is_empty(),
                "{what}: {} pixels differ, the first at {:?}\nscreencopy: {}\ncapture: {}",
                differences.len(),
                differences.first(),
                got.describe(),
                want.describe()
            );
        };

        let captured = probes::capture_output(&s, "SHOT", &dir.join("capture.png"));
        assert_eq!((captured.width, captured.height), (800, 600));
        let (whole, report) = probes::screencopy(&s, "SHOT", &dir.join("whole.png"), &[]);
        same("the whole output", &whole, &captured);
        assert_eq!(report["dmabuf"], true, "a whole, upright output is offered as a dma-buf too");
        for version in ["1", "2"] {
            let (old, report) = probes::screencopy(&s, "SHOT", &dir.join("old.png"), &["--version", version]);
            same(&format!("version {version}"), &old, &captured);
            assert_eq!(report["dmabuf"], false);
        }
        let (part, report) = probes::screencopy(&s, "SHOT", &dir.join("part.png"), &["--region", "300,10,200,150"]);
        same("a region", &part, &captured.crop(300, 10, 200, 150));
        assert_eq!(report["dmabuf"], false, "a region is copied on the CPU");
        // A region that reaches past the output is cut off at its edge.
        let (edge, _) = probes::screencopy(&s, "SHOT", &dir.join("edge.png"), &["--region", "700,500,400,400"]);
        same("a region past the edge", &edge, &captured.crop(700, 500, 100, 100));

        // At scale 2 the same logical region is twice the pixels.
        s.ipc().action(json!({ "configure-output": { "output": "SHOT", "scale": 2.0 } })).unwrap();
        s.wait_idle();
        let scaled = probes::capture_output(&s, "SHOT", &dir.join("scaled.png"));
        let (part, _) = probes::screencopy(&s, "SHOT", &dir.join("scaled-part.png"), &["--region", "100,5,150,100"]);
        same("a region at scale 2", &part, &scaled.crop(200, 10, 300, 200));

        // Turned by 90 degrees: captures are upright (600 × 800), screencopy is the monitor's
        // 800 × 600, whose pixel (x, y) is the upright picture's (y, 599 - x).
        s.ipc().action(json!({ "configure-output": { "output": "SHOT", "scale": 1.0, "transform": "90" } })).unwrap();
        s.wait_idle();
        let upright = probes::capture_output(&s, "SHOT", &dir.join("upright.png"));
        assert_eq!((upright.width, upright.height), (600, 800));
        let (wired, report) = probes::screencopy(&s, "SHOT", &dir.join("wired.png"), &[]);
        assert_eq!((wired.width, wired.height), (800, 600));
        assert_eq!(report["dmabuf"], false, "a turned picture is turned on the CPU");
        // The upright `width` × `height` picture that `wired` is as the monitor has it.
        let turned_back = |wired: &Image, width: u32, height: u32| {
            let mut rgb = Vec::with_capacity((width * height * 3) as usize);
            for y in 0..height {
                for x in 0..width {
                    let Rgb(r, g, b) = wired.pixel(height - 1 - y, x);
                    rgb.extend([r, g, b]);
                }
            }
            Image::from_rgb8(width, height, &rgb)
        };
        same("a turned output", &turned_back(&wired, 600, 800), &upright);
        let (part, _) = probes::screencopy(&s, "SHOT", &dir.join("wired-part.png"), &["--region", "50,20,300,200"]);
        assert_eq!((part.width, part.height), (200, 300));
        same("a region of a turned output", &turned_back(&part, 300, 200), &upright.crop(50, 20, 300, 200));
        Ok(())
    }
}

scenario! {
    /// HL-6c: wlr-output-management in a running session: a tool is told the monitors, a
    /// configuration it applies is what the IPC then reports, a test changes nothing, and what
    /// cannot be done fails.
    fn hl6c_output_management_lists_and_arranges_the_outputs() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().output("HEADLESS-2", 1920, 1080, 60).start()?;
        let manage = |args: &[&str]| {
            let mut argv = vec!["output-management"];
            argv.extend_from_slice(args);
            probes::run(&s, &argv, PATIENCE)
        };
        let head = |line: &Value, name: &str| {
            let heads = line["heads"].as_array().unwrap_or_else(|| panic!("no heads in {line}"));
            heads.iter().find(|head| head["name"] == name).cloned().unwrap_or_else(|| panic!("no head {name} in {line}"))
        };
        let listed = manage(&[]);
        let first = head(&listed[0], "HEADLESS-1");
        assert_eq!(first["enabled"], true, "{first}");
        assert_eq!(first["mode"], json!([3840, 2160, 60000]), "{first}");
        assert_eq!(first["position"], json!([0, 0]), "{first}");
        let second = head(&listed[0], "HEADLESS-2");
        assert_eq!(second["modes"], json!([[1920, 1080, 60000]]), "{second}");

        // A test changes nothing.
        let tested = manage(&["--output", "HEADLESS-2", "--scale", "2", "--test"]);
        assert_eq!(tested[1]["result"], "succeeded", "{tested:?}");
        assert_eq!(output(&s.ipc().outputs(), "HEADLESS-2").scale, 1.0);

        // An apply is told back to the tool, and is what the session has.
        let applied = manage(&["--output", "HEADLESS-2", "--scale", "2", "--position", "0,2160"]);
        assert_eq!(applied[1]["result"], "succeeded", "{applied:?}");
        let second = head(&applied[2], "HEADLESS-2");
        assert_eq!((&second["scale"], &second["position"]), (&json!(2.0), &json!([0, 2160])), "{second}");
        let outputs = s.ipc().outputs();
        let now = output(&outputs, "HEADLESS-2");
        assert_eq!((now.scale, now.logical.x, now.logical.y, now.logical.width), (2.0, 0, 2160, 960));
        assert!(now.overridden, "an override, as `configure-output` makes one");

        // Off, and the head stays, disabled; the last monitor cannot go.
        let off = manage(&["--output", "HEADLESS-2", "--off"]);
        assert_eq!(off[1]["result"], "succeeded", "{off:?}");
        assert_eq!(head(&off[2], "HEADLESS-2")["enabled"], false);
        assert_eq!(s.ipc().outputs().len(), 1);
        let last = manage(&["--output", "HEADLESS-1", "--off"]);
        assert_eq!(last[1]["result"], "failed", "{last:?}");
        assert_eq!(s.ipc().outputs().len(), 1);
        let on = manage(&["--output", "HEADLESS-2"]);
        assert_eq!(on[1]["result"], "succeeded", "{on:?}");
        assert_eq!(head(&on[2], "HEADLESS-2")["enabled"], true);
        assert_eq!(s.ipc().outputs().len(), 2);
        Ok(())
    }
}

scenario! {
    /// HL-6d: mirroring in a running session: `configure-output mirror` makes the second output
    /// show what the first shows, fitted into its own shape over black. It is no output of the
    /// session then (no `wl_output`, none of the IPC's), `output-settings` names what it shows,
    /// it follows what the first shows, and clearing the key makes it a screen again.
    fn hl6d_an_output_mirrors_another() -> Result<(), Skip> {
        gate()?;
        // 16:9 on 4:3: the picture is 1920x1080 in the middle, 180 rows of black above and below.
        let s = SessionBuilder::new().output("HEADLESS-2", 1920, 1440, 60).start()?;
        let offered = |s: &Session| {
            probes::run(s, &["outputs"], PATIENCE)[0]["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let mirroring = |s: &Session| {
            let reply = s.ipc().request("output-settings", json!({})).expect("output-settings failed");
            let entry = reply["outputs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["name"] == "HEADLESS-2")
                .cloned()
                .expect("HEADLESS-2 is listed");
            (entry["mirroring"].clone(), entry["current"].is_null())
        };
        assert_eq!(offered(&s), ["HEADLESS-1", "HEADLESS-2"]);
        assert_eq!(mirroring(&s), (Value::Null, false));

        s.ipc()
            .action(json!({ "configure-output": { "output": "HEADLESS-2", "mirror": "HEADLESS-1" } }))
            .expect("configure-output failed");
        wait_until("HEADLESS-2 to mirror", PATIENCE, || (s.ipc().outputs().len() == 1).then_some(()));
        assert_eq!(offered(&s), ["HEADLESS-1"]);
        assert_eq!(mirroring(&s), (json!("HEADLESS-1"), true));

        // The share of every eighth pixel of rows `from..to` of the mirror that is `colour`.
        let share = |image: &Image, rows: std::ops::Range<u32>, colour: Rgb| {
            let (mut all, mut same) = (0u32, 0u32);
            for y in rows.step_by(8) {
                for x in (0..image.width).step_by(8) {
                    all += 1;
                    same += u32::from(image.pixel(x, y).near(colour, 2));
                }
            }
            f64::from(same) / f64::from(all)
        };
        let (magenta, black) = (Rgb(255, 0, 255), Rgb(0, 0, 0));
        let window = s.solid_window_with("mirrored", [255, 0, 255], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "mirrored" && w.fullscreen && w.output.as_deref() == Some("HEADLESS-1"));
        let shown = wait_until("the mirror to show the window", PATIENCE, || {
            s.wait_idle();
            let image = s.readback("HEADLESS-2", None);
            (share(&image, 180..1260, magenta) > 0.99).then_some(image)
        });
        assert_eq!((shown.width, shown.height), (1920, 1440));
        assert_eq!(share(&shown, 0..180, black), 1.0, "black above the picture");
        assert_eq!(share(&shown, 1260..1440, black), 1.0, "black below the picture");

        // It follows what the first output shows.
        drop(window);
        s.ipc().wait_no_window(|w| w.app_id == "mirrored", PATIENCE);
        wait_until("the mirror to show the window gone", PATIENCE, || {
            s.wait_idle();
            (share(&s.readback("HEADLESS-2", None), 180..1260, magenta) == 0.0).then_some(())
        });

        // A screen again.
        s.ipc()
            .action(json!({ "configure-output": { "output": "HEADLESS-2", "clear": ["mirror"] } }))
            .expect("configure-output failed");
        wait_until("HEADLESS-2 to be a screen again", PATIENCE, || (s.ipc().outputs().len() == 2).then_some(()));
        assert_eq!(offered(&s), ["HEADLESS-1", "HEADLESS-2"]);
        assert_eq!(mirroring(&s), (Value::Null, false));
        Ok(())
    }
}

scenario! {
    /// HL-6e: zoom in a running session: the `zoom` action magnifies what the display shows of
    /// the output (the readback), the IPC says by how much, and a capture is of the output as it
    /// is. At 100 % the display shows what it showed.
    fn hl6e_zoom_magnifies_the_display_and_no_capture() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _window = s.solid_window("zoomed", [0, 200, 255]);
        s.wait_window(|w| w.app_id == "zoomed" && w.visible);
        s.park_pointer();
        s.wait_idle();
        let before = s.readback("HEADLESS-1", None);
        let capture = |name: &str| probes::capture_output(&s, "HEADLESS-1", &s.dirs().path().join(name));
        let captured = capture("before.png");

        let reply = s.ipc().action(json!({ "zoom": "400" })).expect("zoom failed");
        assert_eq!(reply["output"], "HEADLESS-1", "{reply}");
        assert_eq!(output(&s.ipc().outputs(), "HEADLESS-1").zoom, 4.0);
        s.wait_idle();
        // The pointer is in the top-left corner: the display shows that sixteenth of the output,
        // four times as large. Away from edges every pixel is the one it magnifies.
        let zoomed = s.readback("HEADLESS-1", None);
        assert_ne!(zoomed, before, "the display shows the output as before");
        let (mut same, mut all) = (0u32, 0u32);
        for y in (400..2160).step_by(40) {
            for x in (400..3840).step_by(40) {
                all += 1;
                same += u32::from(zoomed.pixel(x, y).near(before.pixel(x / 4, y / 4), 1));
            }
        }
        assert!(same * 100 >= all * 98, "{same} of {all} sampled pixels are the magnified output's");
        // A capture is of the output as it is.
        let during = capture("during.png");
        let differences = during.differences(&captured, 1, |_, _| false);
        assert!(differences.is_empty(), "{} pixels of the capture changed with the zoom", differences.len());

        // A step out of a step in is where it was; 100 % is the output as it was.
        s.ipc().action(json!({ "zoom": "+25" })).expect("zoom failed");
        assert_eq!(output(&s.ipc().outputs(), "HEADLESS-1").zoom, 5.0);
        s.ipc().action(json!({ "zoom": { "change": "-25", "output": "HEADLESS-1" } })).expect("zoom failed");
        assert_eq!(output(&s.ipc().outputs(), "HEADLESS-1").zoom, 4.0);
        s.ipc().action(json!({ "zoom": "100" })).expect("zoom failed");
        assert_eq!(output(&s.ipc().outputs(), "HEADLESS-1").zoom, 1.0);
        s.wait_idle();
        assert_eq!(s.readback("HEADLESS-1", None), before, "at 100 % the display shows what it showed");
        let err = s.ipc().action(json!({ "zoom": { "change": "200", "output": "DP-9" } })).unwrap_err();
        assert_eq!(err.code(), Some(skarn_ipc::ErrorCode::NoSuchOutput), "{err:?}");
        Ok(())
    }
}

/// The ICC profile of a Display P3 monitor with a power curve of 2.35, as a calibration writes
/// one: version 2, the three colorants adapted to D50, and a one-entry `curv` per channel.
fn display_p3_profile() -> Vec<u8> {
    let fixed = |value: f64| ((value * 65536.0).round() as i32).to_be_bytes();
    let xyz = |value: [f64; 3]| {
        let mut tag = b"XYZ \0\0\0\0".to_vec();
        value.iter().for_each(|v| tag.extend(fixed(*v)));
        tag
    };
    let mut curve = b"curv\0\0\0\0".to_vec();
    curve.extend(1u32.to_be_bytes());
    curve.extend(((2.35f64 * 256.0).round() as u16).to_be_bytes());
    let tags: [(&[u8; 4], Vec<u8>); 6] = [
        (b"rXYZ", xyz([0.51512, 0.24120, -0.00105])),
        (b"gXYZ", xyz([0.29198, 0.69225, 0.04189])),
        (b"bXYZ", xyz([0.15710, 0.06657, 0.78407])),
        (b"rTRC", curve.clone()),
        (b"gTRC", curve.clone()),
        (b"bTRC", curve),
    ];
    let mut out = vec![0u8; 128];
    out[8] = 2;
    out[12..16].copy_from_slice(b"mntr");
    out[16..20].copy_from_slice(b"RGB ");
    out[20..24].copy_from_slice(b"XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    out.extend((tags.len() as u32).to_be_bytes());
    let mut offset = 132 + tags.len() * 12;
    for (signature, data) in &tags {
        out.extend(*signature);
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tags {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let size = out.len() as u32;
    out[0..4].copy_from_slice(&size.to_be_bytes());
    out
}

scenario! {
    /// HL-6g: `[general] linear_blending`: a white window at half opacity over the background
    /// shows half of the light there, where it shows half of the code values without the key
    /// (the display's SDR curve is a power of 2.2). The background beside it, which is opaque,
    /// is the same bytes either way.
    fn hl6g_linear_blending_blends_light_and_leaves_what_is_opaque() -> Result<(), Skip> {
        gate()?;
        let mut backgrounds = Vec::new();
        for linear in [false, true] {
            let s = SessionBuilder::new()
                .config(&format!("[general]\nlinear_blending = {linear}\n"))
                .start()?;
            let _veil = s.solid_window_with("veil", [255, 255, 255], &["--size", "600x400", "--alpha", "0.5"]);
            let window = s.wait_window(|w| w.app_id == "veil" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let g = window.geometry;
            let at = |x: i32, y: i32| s.readback("HEADLESS-1", Some(LogicalRect::new(x - 4, y - 4, 8, 8))).pixel(4, 4);
            let veil = at(g.x + g.width / 2, g.y + g.height / 2);
            // Far from the window, its shadow and the parked pointer.
            let behind = at(g.x + g.width + 300, g.y + g.height + 200);
            backgrounds.push(behind);
            let alpha = 128.0 / 255.0;
            let expected = |behind: u8| -> f64 {
                let behind = f64::from(behind) / 255.0;
                if linear {
                    (alpha + behind.powf(2.2) * (1.0 - alpha)).powf(1.0 / 2.2) * 255.0
                } else {
                    (alpha + behind * (1.0 - alpha)) * 255.0
                }
            };
            for (shown, behind) in [(veil.0, behind.0), (veil.1, behind.1), (veil.2, behind.2)] {
                let expected = expected(behind);
                assert!(
                    (f64::from(shown) - expected).abs() <= 1.5,
                    "linear {linear}: the veil is {veil:?} over {behind:?}, not {expected:.1}"
                );
            }
        }
        assert_eq!(backgrounds[0], backgrounds[1], "what is opaque changed with the blending");
        Ok(())
    }
}

scenario! {
    /// HL-6f: an ICC profile in a running session: `configure-output` with `icc_profile` makes
    /// the display show content in the monitor's own primaries and curve (the readback), a
    /// capture stays sRGB, and clearing it makes the display an sRGB one again. A file that is
    /// no profile is refused.
    fn hl6f_an_icc_profile_changes_the_display_and_no_capture() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _window = s.solid_window_with("profiled", [255, 0, 0], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "profiled" && w.visible && w.fullscreen);
        s.park_pointer();
        s.wait_idle();
        let red = Rgb(255, 0, 0);
        let middle = |image: &Image| image.pixel(image.width / 2, image.height / 2);
        let before = s.readback("HEADLESS-1", None);
        assert_eq!(middle(&before), red, "{}", before.describe());
        let capture = |name: &str| probes::capture_output(&s, "HEADLESS-1", &s.dirs().path().join(name));
        let captured = capture("before.png");
        assert!(middle(&captured).near(red, 1), "{}", captured.describe());

        let profile = s.dirs().path().join("monitor.icc");
        std::fs::write(&profile, display_p3_profile()).expect("the profile is written");
        s.ipc()
            .action(json!({ "configure-output": { "output": "HEADLESS-1", "icc_profile": profile } }))
            .expect("configure-output failed");
        // sRGB's red is 0.8225, 0.0332 and 0.0171 of a Display P3 monitor's primaries in light;
        // through a curve of 2.35 the monitor is driven with 235, 60, 45.
        let own = Rgb(235, 60, 45);
        let shown = wait_until("the display to show the monitor's own red", PATIENCE, || {
            s.wait_idle();
            let shown = s.readback("HEADLESS-1", None);
            middle(&shown).near(own, 1).then_some(shown)
        });
        assert!(
            shown.fraction(|pixel| pixel.near(own, 1)) > 0.95,
            "{}",
            shown.describe()
        );
        // A capture is of the content, in sRGB, whatever the monitor is.
        let during = capture("during.png");
        let differences = during.differences(&captured, 1, |_, _| false);
        assert!(differences.is_empty(), "{} pixels of the capture changed with the profile", differences.len());

        // What is no profile is refused and changes nothing.
        let other = s.dirs().path().join("something-else.icc");
        std::fs::write(&other, b"nothing of the kind").expect("the file is written");
        let err = s
            .ipc()
            .action(json!({ "configure-output": { "output": "HEADLESS-1", "icc_profile": other } }))
            .unwrap_err();
        assert_eq!(err.code(), Some(skarn_ipc::ErrorCode::InvalidParams), "{err:?}");
        s.wait_idle();
        assert_eq!(s.readback("HEADLESS-1", None), shown, "a refused profile changed the display");

        // Cleared: an sRGB display again.
        s.ipc()
            .action(json!({ "configure-output": { "output": "HEADLESS-1", "clear": ["icc_profile"] } }))
            .expect("configure-output failed");
        wait_until("the display to show red as it is", PATIENCE, || {
            s.wait_idle();
            (s.readback("HEADLESS-1", None) == before).then_some(())
        });
        Ok(())
    }
}

/// A readback of `rect` of `output` with the encoding Skarn reports for it.
fn readback_encoded(s: &Session, output: &str, rect: Option<LogicalRect>) -> (String, Image) {
    let path = s.dirs().path().join(format!("hdr-{}.png", std::process::id()));
    let info = s.ctl().readback(output, &path, rect);
    let image = Image::load(&path).unwrap_or_else(|err| panic!("{err}"));
    (info.encoding, image)
}

/// The encoding `output`'s readback is in once it is idle: `srgb8` or `pq16`.
fn encoding(s: &Session, output: &str) -> String {
    s.wait_idle();
    readback_encoded(s, output, Some(LogicalRect::new(0, 0, 8, 8))).0
}

/// Asserts that every pixel of a 16-bit PQ image is grey at `nits` cd/m², within `percent`.
fn assert_pq_grey(image: &Image, nits: f64, percent: f64, what: &str) {
    assert_eq!(image.depth, 16, "{what}: not 16 bits");
    for y in 0..image.height {
        for x in 0..image.width {
            let samples = image.samples(x, y);
            for sample in samples {
                let shown = pq_to_nits(f64::from(sample) / 65535.0);
                assert!(
                    (shown - nits).abs() <= nits * percent / 100.0,
                    "{what}: ({x}, {y}) is {samples:?} = {shown:.1} cd/m², not {nits} ± {percent}%"
                );
            }
        }
    }
}

scenario! {
    /// HL-7: a headless HDR output with `hdr = "on"` reads back as 16-bit PQ; an sRGB client on
    /// it is at `sdr_white` (203 cd/m²), a PQ client at the luminances it painted; `toggle-hdr`
    /// switches the output to SDR (8-bit sRGB) and back.
    fn hl7_hdr_output_and_a_pq_client() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .no_outputs()
            .hdr_output("HEADLESS-1", 1920, 1080, 60)
            .config("[outputs.HEADLESS-1]\nhdr = \"on\"\n")
            .start()?;
        let pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let pq_window = s.wait_window(|w| w.app_id == "pq" && w.visible);
        let _srgb = s.solid_window_with("srgb", [255, 255, 255], &["--size", "300x200"]);
        let srgb_window = s.wait_window(|w| w.app_id == "srgb" && w.visible && w.focused);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        s.park_pointer();
        s.wait_idle();

        let (encoded, whole) = readback_encoded(&s, "HEADLESS-1", None);
        assert_eq!(encoded, "pq16");
        assert_eq!((whole.width, whole.height, whole.depth), (1920, 1080, 16));

        // The sRGB client: white at SDR white.
        let (_, srgb) = readback_encoded(&s, "HEADLESS-1", Some(inside(&srgb_window, out, 4)));
        assert_pq_grey(&srgb, 203.0, 2.0, "the sRGB client");

        // The PQ client: paper white on its left, the highlight on its right, where the sRGB
        // window (centred over it) does not cover it.
        let geometry = pq_window.geometry;
        assert_eq!((geometry.width, geometry.height), (1200, 600));
        let strip = |x: i32| {
            LogicalRect::new(geometry.x - out.logical.x + x, geometry.y - out.logical.y + 20, 150, geometry.height - 40)
        };
        let (_, paper) = readback_encoded(&s, "HEADLESS-1", Some(strip(20)));
        assert_pq_grey(&paper, 203.0, 5.0, "the PQ client's paper white");
        let (_, highlight) = readback_encoded(&s, "HEADLESS-1", Some(strip(geometry.width - 170)));
        assert_pq_grey(&highlight, 1000.0, 5.0, "the PQ client's highlight");

        // `toggle-hdr` switches the output's framebuffer to SDR and back.
        s.ipc().action(json!({ "toggle-hdr": "HEADLESS-1" })).expect("toggle-hdr failed");
        wait_until("SDR after toggle-hdr", PATIENCE, || (encoding(&s, "HEADLESS-1") == "srgb8").then_some(()));
        let (_, srgb) = readback_encoded(&s, "HEADLESS-1", Some(inside(&srgb_window, out, 4)));
        assert!(srgb.all_near(Rgb(255, 255, 255), 0), "{}", srgb.describe());
        s.ipc().action(json!({ "toggle-hdr": "HEADLESS-1" })).expect("toggle-hdr failed");
        wait_until("HDR after toggle-hdr", PATIENCE, || (encoding(&s, "HEADLESS-1") == "pq16").then_some(()));
        let (_, srgb) = readback_encoded(&s, "HEADLESS-1", Some(inside(&srgb_window, out, 4)));
        assert_pq_grey(&srgb, 203.0, 2.0, "the sRGB client after toggling back");
        Ok(())
    }
}

scenario! {
    /// A Windows scRGB client (`create_windows_scrgb`, extended linear sRGB, 1.0 = 80 cd/m²) on an
    /// HDR output reads back at the luminances it painted: 8-bit codes are linear light there, so
    /// grey 40 cd/m² on its left and 80 cd/m² (code 255) on its right.
    fn hl7_scrgb_client_on_an_hdr_output() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .no_outputs()
            .hdr_output("HEADLESS-1", 1920, 1080, 60)
            .config("[outputs.HEADLESS-1]\nhdr = \"on\"\n")
            .start()?;
        let scrgb = s.spawn(&[
            "e2e-pq-window", "--scrgb", "--app-id", "scrgb", "--size", "1200x600", "--nits", "40", "--highlight", "80",
        ]);
        let ready = scrgb.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        assert_eq!(ready["scrgb"], true, "{ready}");
        let window = s.wait_window(|w| w.app_id == "scrgb" && w.visible);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        s.park_pointer();
        s.wait_idle();
        let (encoded, _) = readback_encoded(&s, "HEADLESS-1", Some(LogicalRect::new(0, 0, 8, 8)));
        assert_eq!(encoded, "pq16");
        let geometry = window.geometry;
        let strip = |x: i32| {
            LogicalRect::new(geometry.x - out.logical.x + x, geometry.y - out.logical.y + 20, 150, geometry.height - 40)
        };
        // Code 127 of 255 is 39.8 cd/m².
        let (_, left) = readback_encoded(&s, "HEADLESS-1", Some(strip(20)));
        assert_pq_grey(&left, 40.0, 4.0, "the scRGB client at 40 cd/m²");
        let (_, right) = readback_encoded(&s, "HEADLESS-1", Some(strip(geometry.width - 170)));
        assert_pq_grey(&right, 80.0, 4.0, "the scRGB client at 80 cd/m²");
        Ok(())
    }
}

/// The mean of a 16-bit PQ image, cd/m² per channel (BT.2020 red, green, blue).
fn mean_nits(image: &Image) -> [f64; 3] {
    assert_eq!(image.depth, 16, "not 16 bits");
    let mut sum = [0.0; 3];
    for y in 0..image.height {
        for x in 0..image.width {
            for (total, sample) in sum.iter_mut().zip(image.samples(x, y)) {
                *total += pq_to_nits(f64::from(sample) / 65535.0);
            }
        }
    }
    sum.map(|total| total / f64::from(image.width * image.height))
}

/// Every sample of an image, to compare two readbacks bit for bit.
fn all_samples(image: &Image) -> Vec<[u16; 3]> {
    (0..image.height).flat_map(|y| (0..image.width).map(move |x| (x, y))).map(|(x, y)| image.samples(x, y)).collect()
}

/// The luminance of BT.2020 cd/m² (BT.2100's weights).
fn luminance([r, g, b]: [f64; 3]) -> f64 {
    0.2627 * r + 0.6780 * g + 0.0593 * b
}

/// Changes `HEADLESS-1`'s settings with `configure-output` and waits until `applied` says the
/// output has them and the frames they caused are out.
fn configure_hdr(s: &Session, settings: serde_json::Value, applied: impl Fn(&skarn_ipc::model::HdrInfo) -> bool) {
    let mut arguments = settings;
    arguments["output"] = json!("HEADLESS-1");
    s.ipc().action(json!({ "configure-output": arguments })).expect("configure-output failed");
    wait_until("the output's new SDR mapping", PATIENCE, || applied(&output(&s.ipc().outputs(), "HEADLESS-1").hdr).then_some(()));
    s.wait_idle();
}

scenario! {
    /// `[general] linear_blending` on an output in HDR mode: a frame with a PQ client in it is
    /// composed as without the key, so the whole frame is the same samples in a session with
    /// the key and in one without (the PQ client's, and the translucent sRGB window's beside
    /// it). Without the PQ client the translucent window is blended in light, and lighter.
    fn hl7_linear_blending_never_reaches_a_frame_with_a_pq_client() -> Result<(), Skip> {
        gate()?;
        let mut frames = Vec::new();
        let mut veils = Vec::new();
        for linear in [false, true] {
            let s = SessionBuilder::new()
                .no_outputs()
                .hdr_output("HEADLESS-1", 1920, 1080, 60)
                .config(&format!("[general]\nlinear_blending = {linear}\n[outputs.HEADLESS-1]\nhdr = \"on\"\n"))
                .start()?;
            let _veil = s.solid_window_with("veil", [255, 255, 255], &["--size", "300x200", "--alpha", "0.5"]);
            let veil = s.wait_window(|w| w.app_id == "veil" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let outputs = s.ipc().outputs();
            let out = output(&outputs, "HEADLESS-1");
            // SDR content only: the veil's luminance, blended as the session blends.
            veils.push(luminance(mean_nits(&readback_encoded(&s, "HEADLESS-1", Some(inside(&veil, out, 8))).1)));

            let pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000"]);
            let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
            assert_eq!(ready["event"], "ready", "{ready}");
            s.wait_window(|w| w.app_id == "pq" && w.visible);
            s.park_pointer();
            s.wait_idle();
            let (_, frame) = readback_encoded(&s, "HEADLESS-1", None);
            assert_eq!(frame.depth, 16, "the output is in HDR mode");
            frames.push(all_samples(&frame));
        }
        assert!(frames[0] == frames[1], "a frame with a PQ client in it changed with the blending");
        // Half of white's light is far more than what half of its PQ signal stands for.
        assert!(veils[1] > veils[0] * 2.0, "{veils:?}");
        Ok(())
    }
}

scenario! {
    /// An output of a second GPU (a second renderer of the compositor stands in for it): its
    /// frames are composed on the first GPU and brought over, in a dma-buf and through memory.
    /// A whole session on such an output, in HDR mode with a PQ client, a translucent sRGB
    /// window and the pointer on it, reads back the very samples of the same session on an
    /// output of the first GPU; so does a second output beside it in SDR, turned and scaled.
    fn hl7_an_output_of_a_second_gpu_shows_what_the_first_composed() -> Result<(), Skip> {
        gate()?;
        let mut frames = Vec::new();
        for gpu in [None, Some(false), Some(true)] {
            let builder = SessionBuilder::new()
                .no_outputs()
                .hdr_output("HEADLESS-1", 1920, 1080, 60)
                .output("HEADLESS-2", 800, 600, 60)
                .config("[outputs.HEADLESS-1]\nhdr = \"on\"\n[outputs.HEADLESS-2]\ntransform = \"90\"\nscale = 1.25\n");
            let builder = match gpu {
                Some(copy) => builder.second_gpu("HEADLESS-1", copy).second_gpu("HEADLESS-2", copy),
                None => builder,
            };
            let s = builder.start()?;
            let pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000"]);
            let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
            assert_eq!(ready["event"], "ready", "{ready}");
            s.wait_window(|w| w.app_id == "pq" && w.visible);
            let _veil = s.solid_window_with("veil", [255, 255, 255], &["--size", "300x200", "--alpha", "0.5"]);
            s.wait_window(|w| w.app_id == "veil" && w.visible);
            // The pointer on the HDR output, over the PQ client.
            s.ctl().pointer_move(400.0, 300.0);
            s.wait_idle();
            let (encoded, first) = readback_encoded(&s, "HEADLESS-1", None);
            assert_eq!(encoded, "pq16", "the output is in HDR mode");
            let (_, second) = readback_encoded(&s, "HEADLESS-2", None);
            // Read back as the screen shows it: upright, so turned a quarter.
            assert_eq!((second.width, second.height), (600, 800));
            frames.push((all_samples(&first), all_samples(&second)));
        }
        assert!(frames[0].0 == frames[1].0, "the HDR frame that crossed in a dma-buf is not the one composed");
        assert!(frames[0].0 == frames[2].0, "the HDR frame that crossed through memory is not the one composed");
        assert!(frames[0].1 == frames[1].1, "the turned frame that crossed in a dma-buf is not the one composed");
        assert!(frames[0].1 == frames[2].1, "the turned frame that crossed through memory is not the one composed");
        Ok(())
    }
}

scenario! {
    /// The SDR mapping of an output in HDR mode (`sdr_saturation`, `sdr_white`), changed live,
    /// moves an sRGB window as it says and leaves the PQ window beside it bit for bit as it was:
    /// the saturation scales the colour's distance from its own luminance and keeps the
    /// luminance, the white level scales every channel, and 0.0 is grey.
    fn hl7_sdr_settings_move_sdr_content_and_never_a_pq_client() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .no_outputs()
            .hdr_output("HEADLESS-1", 1920, 1080, 60)
            .config("[outputs.HEADLESS-1]\nhdr = \"on\"\n")
            .start()?;
        let pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--size", "1200x600", "--nits", "203", "--highlight", "1000"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let pq_window = s.wait_window(|w| w.app_id == "pq" && w.visible);
        // A colour that stays inside BT.2020 at every setting used here.
        let _srgb = s.solid_window_with("srgb", [180, 130, 100], &["--size", "300x200"]);
        let srgb_window = s.wait_window(|w| w.app_id == "srgb" && w.visible && w.focused);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        assert_eq!(out.hdr.sdr_saturation, 1.0);
        s.park_pointer();
        s.wait_idle();

        let geometry = pq_window.geometry;
        let strip = |x: i32| {
            LogicalRect::new(geometry.x - out.logical.x + x, geometry.y - out.logical.y + 20, 150, geometry.height - 40)
        };
        let pq_client = || {
            let (_, paper) = readback_encoded(&s, "HEADLESS-1", Some(strip(20)));
            let (_, highlight) = readback_encoded(&s, "HEADLESS-1", Some(strip(geometry.width - 170)));
            (all_samples(&paper), all_samples(&highlight))
        };
        let sdr_client = || mean_nits(&readback_encoded(&s, "HEADLESS-1", Some(inside(&srgb_window, out, 4))).1);
        let near = |got: f64, want: f64, what: &str| {
            assert!((got - want).abs() <= want.abs() * 0.02 + 0.15, "{what}: {got:.2} cd/m², not {want:.2}");
        };

        let pq_exact = pq_client();
        let exact = sdr_client();
        let y = luminance(exact);
        assert!(exact[0] > exact[1] && exact[1] > exact[2], "{exact:?}");

        // More vivid: each channel 1.6 times as far from the colour's luminance, which stays.
        configure_hdr(&s, json!({ "sdr_saturation": 1.6 }), |hdr| hdr.sdr_saturation == 1.6);
        let vivid = sdr_client();
        near(luminance(vivid), y, "the luminance at 1.6");
        for k in 0..3 {
            near(vivid[k], y + 1.6 * (exact[k] - y), "a channel at 1.6");
        }
        assert_eq!(pq_client(), pq_exact, "the PQ client moved with sdr_saturation");

        // Brighter SDR white: every channel by 300 / 203, the saturation as it was.
        configure_hdr(&s, json!({ "sdr_white": 300.0 }), |hdr| hdr.sdr_white == 300.0 && hdr.sdr_saturation == 1.6);
        let bright = sdr_client();
        for k in 0..3 {
            near(bright[k], vivid[k] * 300.0 / 203.0, "a channel at sdr_white 300");
        }
        assert_eq!(pq_client(), pq_exact, "the PQ client moved with sdr_white");

        // No saturation: the grey of the colour's luminance.
        configure_hdr(&s, json!({ "sdr_saturation": 0.0 }), |hdr| hdr.sdr_saturation == 0.0);
        let grey = sdr_client();
        for channel in grey {
            near(channel, y * 300.0 / 203.0, "a channel at 0.0");
        }
        assert_eq!(pq_client(), pq_exact, "the PQ client moved with sdr_saturation = 0");

        // And back: exactly the picture it started with.
        configure_hdr(&s, json!({ "sdr_saturation": 1.0, "sdr_white": 203.0 }), |hdr| {
            hdr.sdr_saturation == 1.0 && hdr.sdr_white == 203.0
        });
        let back = sdr_client();
        for k in 0..3 {
            near(back[k], exact[k], "a channel back at the defaults");
        }
        assert_eq!(pq_client(), pq_exact);
        Ok(())
    }
}

scenario! {
    /// A Windows scRGB client on an HDR output is absolute: 40 and 80 cd/m² where it painted
    /// them, and the very same pixels whatever the SDR white level, curve and saturation are.
    fn hl7_scrgb_client_ignores_every_sdr_setting() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .no_outputs()
            .hdr_output("HEADLESS-1", 1920, 1080, 60)
            .config("[outputs.HEADLESS-1]\nhdr = \"on\"\n")
            .start()?;
        let scrgb = s.spawn(&[
            "e2e-pq-window", "--scrgb", "--app-id", "scrgb", "--size", "1200x600", "--nits", "40", "--highlight", "80",
        ]);
        let ready = scrgb.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let window = s.wait_window(|w| w.app_id == "scrgb" && w.visible);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        s.park_pointer();
        s.wait_idle();
        let geometry = window.geometry;
        let strip = |x: i32| {
            LogicalRect::new(geometry.x - out.logical.x + x, geometry.y - out.logical.y + 20, 150, geometry.height - 40)
        };
        let shown = || {
            let (_, left) = readback_encoded(&s, "HEADLESS-1", Some(strip(20)));
            let (_, right) = readback_encoded(&s, "HEADLESS-1", Some(strip(geometry.width - 170)));
            assert_pq_grey(&left, 40.0, 4.0, "the scRGB client at 40 cd/m²");
            assert_pq_grey(&right, 80.0, 4.0, "the scRGB client at 80 cd/m²");
            (all_samples(&left), all_samples(&right))
        };
        let exact = shown();
        configure_hdr(&s, json!({ "sdr_white": 300.0 }), |hdr| hdr.sdr_white == 300.0);
        assert_eq!(shown(), exact, "the scRGB client moved with sdr_white");
        configure_hdr(&s, json!({ "sdr_saturation": 1.7, "sdr_transfer": "srgb" }), |hdr| {
            hdr.sdr_saturation == 1.7 && hdr.sdr_transfer == "srgb"
        });
        assert_eq!(shown(), exact, "the scRGB client moved with sdr_saturation or sdr_transfer");
        configure_hdr(&s, json!({ "sdr_white": 100.0, "sdr_saturation": 0.0 }), |hdr| hdr.sdr_white == 100.0);
        assert_eq!(shown(), exact, "the scRGB client moved with a low sdr_white");
        Ok(())
    }
}

/// The part of `image` (an output's pixels, at `scale`) that the logical `rect` covers.
fn crop_logical(image: &Image, rect: LogicalRect, scale: f64) -> Image {
    let px = |v: i32| (f64::from(v) * scale).round() as u32;
    image.crop(px(rect.x), px(rect.y), px(rect.width), px(rect.height))
}

scenario! {
    /// `set-window-no-screencast`: a capture of the output (ext-image-copy-capture, what screen
    /// sharing and recorders use) has opaque black where the marked window is, the window beside
    /// it as it is, and the screen itself goes on showing both. Lifting the mark brings the
    /// window back; with `app` a window the application opens afterwards is black from its first
    /// capture.
    fn hl9_no_screencast_blacks_a_window_out_of_captures_and_not_off_the_screen() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _secret = s.solid_window_with("secret", [200, 40, 40], &["--size", "400x300"]);
        let secret = s.wait_window(|w| w.app_id == "secret" && w.visible);
        let _plain = s.solid_window_with("plain", [40, 40, 200], &["--size", "300x200"]);
        let plain = s.wait_window(|w| w.app_id == "plain" && w.visible);
        // Side by side, so that neither covers the other.
        let place = |id: &str, x: i32, y: i32| {
            s.ipc().action(json!({ "move-window": { "id": id, "x": x, "y": y } })).expect("move-window failed");
            s.wait_window(|w| w.id == id && w.geometry.x == x && w.geometry.y == y)
        };
        let secret = place(&secret.id, 100, 100);
        let plain = place(&plain.id, 700, 100);
        let outputs = s.ipc().outputs();
        let out = output(&outputs, "HEADLESS-1");
        s.park_pointer();
        s.wait_idle();
        let shot = |name: &str| probes::capture_output(&s, "HEADLESS-1", &s.dirs().path().join(name));
        let of = |image: &Image, window: &Window| crop_logical(image, inside(window, out, 6), out.scale);
        let (red, blue, black) = (Rgb(200, 40, 40), Rgb(40, 40, 200), Rgb(0, 0, 0));
        let mark = |arguments: serde_json::Value| {
            s.ipc().action(json!({ "set-window-no-screencast": arguments })).expect("set-window-no-screencast failed")
        };

        // Unmarked: the capture shows both.
        assert!(!secret.no_screencast);
        let before = shot("before.png");
        assert!(of(&before, &secret).all_near(red, 1), "{}", of(&before, &secret).describe());
        assert!(of(&before, &plain).all_near(blue, 1), "{}", of(&before, &plain).describe());

        // Marked (the action toggles by default): black in the capture, shown on the screen.
        mark(json!({ "id": secret.id }));
        s.wait_window(|w| w.id == secret.id && w.no_screencast);
        s.wait_idle();
        let marked = shot("marked.png");
        assert!(of(&marked, &secret).all_near(black, 0), "{}", of(&marked, &secret).describe());
        assert!(of(&marked, &plain).all_near(blue, 1), "{}", of(&marked, &plain).describe());
        let screen = s.readback("HEADLESS-1", Some(inside(&secret, out, 6)));
        assert!(screen.all_near(red, 1), "the screen shows {}", screen.describe());
        assert!(!s.ipc().windows().iter().any(|w| w.id == plain.id && w.no_screencast));

        // Lifted: the capture shows it again.
        mark(json!({ "id": secret.id, "state": "off" }));
        s.wait_window(|w| w.id == secret.id && !w.no_screencast);
        s.wait_idle();
        let lifted = shot("lifted.png");
        assert!(of(&lifted, &secret).all_near(red, 1), "{}", of(&lifted, &secret).describe());

        // The whole application: a window it opens afterwards is marked before anyone asks.
        mark(json!({ "id": secret.id, "state": "on", "app": true }));
        let _second = s.solid_window_with("secret", [200, 200, 40], &["--size", "200x150"]);
        let second = s.wait_window(|w| w.app_id == "secret" && w.id != secret.id && w.visible && w.no_screencast);
        let second = place(&second.id, 100, 520);
        s.wait_idle();
        let app = shot("app.png");
        assert!(of(&app, &secret).all_near(black, 0), "{}", of(&app, &secret).describe());
        assert!(of(&app, &second).all_near(black, 0), "{}", of(&app, &second).describe());
        assert!(of(&app, &plain).all_near(blue, 1), "{}", of(&app, &plain).describe());
        let screen = s.readback("HEADLESS-1", Some(inside(&second, out, 6)));
        assert!(screen.all_near(Rgb(200, 200, 40), 1), "the screen shows {}", screen.describe());
        Ok(())
    }
}

scenario! {
    /// HL-7 with `hdr = "auto"`: the output is SDR until a PQ client shows, HDR while it does, and
    /// SDR again `auto_hdr_timeout` after it went; an output without `,hdr` stays SDR.
    fn hl7_auto_hdr_follows_a_pq_client() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .no_outputs()
            .hdr_output("HEADLESS-1", 1280, 720, 60)
            .output("HEADLESS-2", 1280, 720, 60)
            .config(
                "[outputs.HEADLESS-1]\nhdr = \"auto\"\nauto_hdr_timeout = 0.2\n\
                 [outputs.HEADLESS-2]\nhdr = \"on\"\n",
            )
            .start()?;
        let _srgb = s.solid_window("srgb", [0, 128, 255]);
        s.wait_window(|w| w.app_id == "srgb" && w.visible);
        s.park_pointer();
        assert_eq!(encoding(&s, "HEADLESS-1"), "srgb8");
        assert_eq!(encoding(&s, "HEADLESS-2"), "srgb8", "an output without ,hdr went HDR");

        let mut pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--size", "400x300", "--nits", "600"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        let window = s.wait_window(|w| w.app_id == "pq" && w.visible);
        assert_eq!(window.output.as_deref(), Some("HEADLESS-1"));
        wait_until("HDR for the PQ client", PATIENCE, || (encoding(&s, "HEADLESS-1") == "pq16").then_some(()));
        let outputs = s.ipc().outputs();
        let (_, shown) = readback_encoded(&s, "HEADLESS-1", Some(inside(&window, output(&outputs, "HEADLESS-1"), 8)));
        assert_pq_grey(&shown, 600.0, 5.0, "the PQ client");

        pq.terminate();
        s.ipc().wait_no_window(|w| w.app_id == "pq", PATIENCE);
        wait_until("SDR once the PQ client went", PATIENCE, || (encoding(&s, "HEADLESS-1") == "srgb8").then_some(()));
        Ok(())
    }
}

/// The activation token HL-8 puts in the harness's own environment, which must never reach a
/// session's processes.
const PARENT_TOKEN: &str = "e2e-parent-activation-token";

/// Activation variables: Skarn sets its own for what it spawns (S1.WM.12), so HL-8 only checks
/// that the parent's never gets through.
const ACTIVATION: &[&str] = &["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"];

scenario! {
    /// HL-8: nothing of the session the tests run from reaches the session's processes, even when
    /// the harness runs in a terminal of another compositor.
    fn hl8_isolation() -> Result<(), Skip> {
        gate()?;
        // A terminal inside another compositor, on the user's bus.
        let user_bus = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
            .unwrap_or_else(|| OsString::from("unix:path=/run/user/1000/bus"));
        let mut parent: Env = skarn_e2e::dirs::process_env();
        for (name, value) in [
            ("DISPLAY", ":0"),
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("HYPRLAND_INSTANCE_SIGNATURE", "e2e-fake-signature"),
            ("SWAYSOCK", "/run/user/1000/sway-ipc.sock"),
            ("NIRI_SOCKET", "/run/user/1000/niri.sock"),
            ("SKARN_SOCKET", "/run/user/1000/skarn/wayland-1.sock"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_SESSION_ID", "3"),
            // A launcher's activation token: Skarn gives what it spawns tokens of its own
            // (xdg-activation, S1.WM.12), never one it was started with.
            ("XDG_ACTIVATION_TOKEN", PARENT_TOKEN),
            ("DESKTOP_STARTUP_ID", PARENT_TOKEN),
        ] {
            parent.insert(name.into(), value.into());
        }
        parent.insert("DBUS_SESSION_BUS_ADDRESS".into(), user_bus.clone());
        let s = SessionBuilder::new()
            .config("[general]\nstartup = [\"sleep 30\"]\n")
            .parent_env(parent)
            .start()?;
        let client = s.solid_window("isolated", [0, 0, 0]);
        s.wait_window(|w| w.app_id == "isolated");
        let tree = wait_until("Skarn's startup command", PATIENCE, || {
            let tree = s.process_tree();
            (tree.len() > 1).then_some(tree)
        });

        let private_bus = OsStr::new(s.bus_address());
        let run = s.dirs().run.as_os_str();
        for pid in tree.iter().copied().chain([client.pid(), s.bus_pid()]) {
            let Some(env) = environ(pid) else { continue };
            let program = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            let get = |name: &str| env.get(OsStr::new(name));
            for name in NEVER {
                if ACTIVATION.contains(name) {
                    assert_ne!(
                        get(name),
                        Some(&OsString::from(PARENT_TOKEN)),
                        "the parent's {name} reached {} ({pid})",
                        program.trim()
                    );
                } else {
                    assert_eq!(get(name), None, "{name} reached {} ({pid})", program.trim());
                }
            }
            for name in env.keys() {
                assert!(
                    !name.to_string_lossy().starts_with("HYPRLAND_"),
                    "{name:?} reached {} ({pid})",
                    program.trim()
                );
            }
            assert_ne!(get("DBUS_SESSION_BUS_ADDRESS"), Some(&user_bus), "the user's bus reached {}", program.trim());
            if pid != s.bus_pid() {
                assert_eq!(get("DBUS_SESSION_BUS_ADDRESS").map(|a| a.as_os_str()), Some(private_bus));
            }
            assert_eq!(get("XDG_RUNTIME_DIR").map(|d| d.as_os_str()), Some(run), "{}", program.trim());
            assert!(
                get("DBUS_SYSTEM_BUS_ADDRESS").is_some_and(|a| a.to_string_lossy().ends_with("/no-system-bus")),
                "{} may reach the system bus",
                program.trim()
            );
            if let Some(display) = get("WAYLAND_DISPLAY") {
                assert_eq!(display, s.wayland_display(), "{} has another Wayland display", program.trim());
            }
            if let Some(socket) = get("SKARN_SOCKET") {
                assert!(Path::new(socket).starts_with(&s.dirs().run), "{} has another Skarn's socket", program.trim());
            }
        }
        // Skarn listens in the private runtime directory only.
        assert!(s.dirs().run.join(s.wayland_display()).exists());
        Ok(())
    }
}

scenario! {
    /// What Skarn started ends when Skarn does: a startup command, a program of the `spawn`
    /// action with a child of its own, one that asks Skarn something on its way out and is
    /// answered, and one that ignores being asked, which is killed after the grace. (None was
    /// told anything. Most programs end by themselves when their display goes; a music player
    /// did not, stayed behind without a window after a logout, and held the sound card's stream
    /// so that nothing could play after the next login.)
    fn hl8_what_skarn_started_ends_with_it() -> Result<(), Skip> {
        gate()?;
        let mut s = SessionBuilder::new()
            .config("[general]\nstartup = [\"sleep 300\"]\n")
            .start()?;
        let answer = s.dirs().run.join("answer-on-the-way-out");
        let spawn = |command: &str| -> u32 {
            let reply = s
                .ipc()
                .action(json!({ "spawn": { "command": command, "env": { "ANSWER": answer.to_str().unwrap() } } }))
                .expect("spawn");
            reply["pid"].as_u64().expect("the pid of what was started") as u32
        };
        let family = spawn("sleep 301 & wait");
        let deaf = spawn("trap '' TERM; sleep 302 & wait");
        // As a program that closes its windows properly does: it needs Skarn once more.
        let asks = spawn("trap '\"$SKARN_EXE\" msg outputs > \"$ANSWER\"; exit 0' TERM; sleep 303 & wait");
        // Until each shell has its child (and its trap), and the startup command runs.
        let sleeping = |seconds: &str| {
            s.process_tree().into_iter().any(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline"))
                    .is_ok_and(|line| line.split(|b| *b == 0).eq([b"sleep".as_slice(), seconds.as_bytes(), b""]))
            })
        };
        wait_until("the four programs", PATIENCE, || {
            ["300", "301", "302", "303"].into_iter().all(sleeping).then_some(())
        });
        // Each leads a process group of its own: a group has members for as long as anything of
        // the program runs.
        let group_left = |leader: u32| {
            let leader = rustix::process::Pid::from_raw(leader as i32).unwrap();
            rustix::process::test_kill_process_group(leader).is_ok()
        };
        let groups = [family, deaf, asks];
        assert!(groups.into_iter().all(group_left));

        let started = std::time::Instant::now();
        let status = s.stop_skarn();
        let took = started.elapsed();
        assert!(status.success(), "Skarn exited with {status}:\n{}", s.log_tail(40));
        // The deaf one costs the grace (3 s), and nothing more than that.
        assert!(took < Duration::from_secs(6), "Skarn took {took:?} to end");
        let killed = s.log().lines().filter(|line| line.contains("did not end when asked")).count();
        assert_eq!(killed, 1, "only the one that ignores the request is killed:\n{}", s.log_tail(40));
        let answered = std::fs::read_to_string(&answer).unwrap_or_default();
        assert!(answered.contains("HEADLESS-1"), "Skarn answered nothing while the programs ended: {answered:?}");
        wait_until("what Skarn started to be gone", PATIENCE, || {
            (!groups.into_iter().any(group_left) && s.leftover_processes().is_empty()).then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// The harness: the test clients' pixels, an X11 window on the session's XWayland.
    fn harness_x11_window_on_xwayland() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().xwayland().start()?;
        let display = s.x_display().expect("no X display").to_owned();
        assert!(display.starts_with(':'));
        let x11 = s.spawn(&["e2e-x11-window", "--class", "e2e-x11", "--colour", "00ff00", "--icon-colour", "0000ff"]);
        x11.wait_json(|line| line["event"] == "mapped");
        let window = s.wait_window(|w| w.xwayland && w.app_id == "e2e-x11" && w.visible);
        assert_eq!(window.pid, Some(x11.pid()));
        s.park_pointer();
        s.wait_idle();
        let outputs = s.ipc().outputs();
        let pixels = s.readback("HEADLESS-1", Some(inside(&window, output(&outputs, "HEADLESS-1"), 8)));
        assert!(pixels.fraction(|p| p.near(Rgb(0, 255, 0), 1)) > 0.99, "{}", pixels.describe());
        Ok(())
    }
}

scenario! {
    /// The harness: the probes that exist against every Skarn (the windows' identities, outputs),
    /// the PQ client's image description, the solid client's icon and reports.
    fn harness_clients_and_probes() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().start()?;
        let _icon = s.solid_window_with("iconic", [10, 20, 30], &["--icon-colour", "00ff00"]);
        let window = s.wait_window(|w| w.app_id == "iconic");
        let listed = probes::toplevels(&s);
        let entry = listed
            .iter()
            .find(|t| t["app_id"] == "iconic")
            .unwrap_or_else(|| panic!("the window is not listed: {listed:?}"));
        assert_eq!(entry["identifier"], json!(window.id));
        assert_eq!(entry["title"], "iconic");

        let pq = s.spawn(&["e2e-pq-window", "--app-id", "pq", "--nits", "203", "--highlight", "1000"]);
        let ready = pq.wait_json(|line| line["event"] == "ready" || line.get("error").is_some());
        assert_eq!(ready["event"], "ready", "{ready}");
        s.wait_window(|w| w.app_id == "pq");
        Ok(())
    }
}

scenario! {
    /// The harness: `SessionBuilder::quickshell_config` copies a (fixture) config, starts `qs` and
    /// talks to it; the copy's PAM configuration is the test's.
    fn harness_quickshell_on_a_fixture() -> Result<(), Skip> {
        gate()?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/qs-fixture");
        let s = SessionBuilder::new().quickshell_config(&fixture).start()?;
        let installed = s.qs_config().unwrap();
        assert!(installed.starts_with(&s.dirs().config));
        let pam = std::fs::read_to_string(installed.join("pam/password.conf")).unwrap();
        assert!(pam.contains("pam_exec.so"), "{pam}");

        let state = s.qs_state();
        assert_eq!(state["fixture"], true, "{state}");
        let bar = s.ipc().wait_for_layer(|l| l.namespace == "skarn-e2e-fixture", PATIENCE);
        assert_eq!(bar.output.as_deref(), Some("HEADLESS-1"));
        assert_eq!(bar.exclusive_zone, 30);
        assert_eq!((bar.geometry.y, bar.geometry.height), (1440 - 30, 30));
        s.park_pointer();
        s.wait_idle();
        let strip = s.readback("HEADLESS-1", Some(LogicalRect::new(1000, 1440 - 20, 200, 10)));
        assert!(strip.fraction(|p| p.near(Rgb(0x20, 0x40, 0x80), 4)) > 0.9, "{}", strip.describe());
        let problems = quickshell::log_problems(&s.qs_log()).len();
        assert_eq!(problems, 0, "{}", s.qs_log());

        // qs restarts (the port's scenarios restart it to check persisted state).
        s.stop_qs();
        s.start_qs();
        assert_eq!(s.qs_state()["fixture"], true);
        Ok(())
    }
}

scenario! {
    /// The harness: the fake notification daemon and MPRIS player answer on the private bus.
    fn harness_fake_services() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("dbus-send")?;
        let s = SessionBuilder::new().start()?;
        let notifications = services::FakeService::notifications(s.bus_address());
        let player = services::FakeService::mpris(s.bus_address(), "e2e", "A Song", true);
        let send = |args: &[&str]| {
            let mut argv = vec!["dbus-send", "--session", "--print-reply"];
            argv.extend_from_slice(args);
            let mut client = s.spawn(&argv);
            let status = client.wait_exit(PATIENCE).expect("dbus-send did not finish");
            assert!(status.success(), "{}", client.log());
            client.log()
        };
        send(&[
            "--dest=org.mpris.MediaPlayer2.e2e",
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player.PlayPause",
        ]);
        player.wait_call("PlayPause", PATIENCE);
        let status = send(&[
            "--dest=org.mpris.MediaPlayer2.e2e",
            "/org/mpris/MediaPlayer2",
            "org.freedesktop.DBus.Properties.Get",
            "string:org.mpris.MediaPlayer2.Player",
            "string:PlaybackStatus",
        ]);
        assert!(status.contains("Paused"), "{status}");
        let reply = send(&[
            "--dest=org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications.Notify",
            "string:e2e",
            "uint32:0",
            "string:",
            "string:Hello",
            "string:World",
            "array:string:",
            "dict:string:variant:",
            "int32:-1",
        ]);
        assert!(reply.contains("uint32 1"), "{reply}");
        notifications.wait_call("Notify Hello|World", PATIENCE);
        Ok(())
    }
}

scenario! {
    /// The harness: `SessionBuilder::portal` runs the portal on the session's private bus.
    fn harness_portal_on_the_private_bus() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().portal().start()?;
        s.wait_log("the portal is ready");
        let portal = s
            .process_tree()
            .into_iter()
            .find(|&pid| {
                let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
                comm.starts_with("xdg-desktop-po")
            })
            .expect("the portal is not among Skarn's children");
        let env = environ(portal).expect("the portal is gone");
        let get = |name: &str| env.get(OsStr::new(name)).map(|value| value.as_os_str());
        assert_eq!(get("DBUS_SESSION_BUS_ADDRESS"), Some(OsStr::new(s.bus_address())));
        assert_eq!(get("SKARN_PORTAL_NO_XDP_RESTART"), Some(OsStr::new("1")));
        Ok(())
    }
}

scenario! {
    /// HL-X1: X clients that read the X resources rather than XSETTINGS (libXcursor: Steam's own
    /// interface, older toolkits) get the cursor size in X pixels: the configured size times the
    /// scale X clients run at (here 32 × 1.5), and the DPI that scale is.
    fn hl_x1_the_x_resources_carry_the_cursor_size_and_dpi() -> Result<(), Skip> {
        use x11rb::{connection::Connection, protocol::xproto::{AtomEnum, ConnectionExt}};
        gate()?;
        let s = SessionBuilder::new()
            .config("[general]\ncursor_size = 32\ncursor_theme = \"Adwaita\"\n")
            .xwayland()
            .start()?;
        let display = wait_until("XWayland", PATIENCE, || s.x_display().map(str::to_owned));
        let (conn, screen) = x11rb::connect(Some(&display)).expect("a connection to XWayland");
        let root = conn.setup().roots[screen].root;
        let resources = wait_until("the X resources", PATIENCE, || {
            let reply = conn
                .get_property(false, root, AtomEnum::RESOURCE_MANAGER, AtomEnum::STRING, 0, 4096)
                .ok()?
                .reply()
                .ok()?;
            let text = String::from_utf8_lossy(&reply.value).into_owned();
            text.contains("Xcursor.size").then_some(text)
        });
        assert!(resources.contains("Xcursor.size:\t48\n"), "{resources:?}");
        assert!(resources.contains("Xcursor.theme:\tAdwaita\n"), "{resources:?}");
        assert!(resources.contains("Xft.dpi:\t144\n"), "{resources:?}");
        // XSETTINGS, which Chromium (Steam's web pages) and GTK read, says the same size.
        let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
        let (selection, settings) = (atom(&format!("_XSETTINGS_S{screen}")), atom("_XSETTINGS_SETTINGS"));
        let owner = conn.get_selection_owner(selection).unwrap().reply().unwrap().owner;
        let data = conn
            .get_property(false, owner, settings, settings, 0, 4096)
            .unwrap()
            .reply()
            .unwrap()
            .value;
        assert_eq!(xsettings_int(&data, "Gtk/CursorThemeSize"), Some(48));
        Ok(())
    }
}

/// The integer setting `name` of an `_XSETTINGS_SETTINGS` property (the XSETTINGS format: a byte
/// order, a serial, a count, then each setting's type, name, serial and value).
fn xsettings_int(data: &[u8], name: &str) -> Option<i32> {
    let little = *data.first()? == 0;
    let u16_at = |at: usize| -> Option<u16> {
        let b = [*data.get(at)?, *data.get(at + 1)?];
        Some(if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) })
    };
    let u32_at = |at: usize| -> Option<u32> {
        let b = [*data.get(at)?, *data.get(at + 1)?, *data.get(at + 2)?, *data.get(at + 3)?];
        Some(if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) })
    };
    let count = u32_at(8)?;
    let mut at = 12;
    let pad = |n: usize| n.div_ceil(4) * 4;
    for _ in 0..count {
        let kind = *data.get(at)?;
        let length = usize::from(u16_at(at + 2)?);
        let key = data.get(at + 4..at + 4 + length)?;
        at += 4 + pad(length) + 4;
        match kind {
            0 => {
                let value = u32_at(at)? as i32;
                if key == name.as_bytes() {
                    return Some(value);
                }
                at += 4;
            }
            1 => at += 4 + pad(u32_at(at)? as usize),
            2 => at += 8,
            _ => return None,
        }
    }
    None
}
