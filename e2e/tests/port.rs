//! The Quickshell port end to end (04 §4.7, "The port"): QS-1…QS-15 and QS-19 are S1.QS.6's,
//! QS-16 and QS-17 S1.QS.7's, QS-18 S1.QS.8's (contract A32). Each owner appends its scenarios
//! here.
//!
//! Scenarios are written with `skarn_e2e::scenario!`, begin with `gate()?` (contract A32) and
//! start their session with `SessionBuilder::new().quickshell()`, which copies the port from
//! `$SKARN_E2E_QS_CONFIG` (`make e2e`: the port's `main`, contract A30) and skips without `qs`
//! (`SKARN_E2E_STRICT=1` fails instead). The copy's lock screen accepts
//! `skarn_e2e::quickshell::TEST_PASSWORD`.

use serde_json::json;
use skarn_e2e::*;

/*
 * Regressions found by running the port on headless Skarn (S1.fix-qs)
 */

/// Fails when Skarn disconnected a client for a protocol error, or `qs` stopped answering.
fn assert_shell_alive(s: &Session) {
    let log = s.log();
    let killed: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("killed by a protocol error"))
        .collect();
    assert!(killed.is_empty(), "{killed:#?}\n{}", s.qs_log());
    let state = s.qs_state();
    assert!(state.is_object(), "{state}");
}

/// Waits until the port's open bar popup (`Popups.active`) is `name` ("" for none).
fn wait_popup(s: &Session, name: &str) {
    wait_until(&format!("the popup {name:?}"), PATIENCE, || {
        (s.qs_state()["popup"] == name).then_some(())
    });
}

/// Whether Skarn says the session is locked.
fn skarn_locked(s: &Session) -> Option<bool> {
    s.ipc().request("session", json!({})).ok()?["session"]["locked"].as_bool()
}

/// The output that has the focus, as Skarn says.
fn focused_output(s: &Session) -> Value {
    s.ipc().request("focus", Value::Null).expect("the focus query failed")["focus"]["output"].clone()
}

/// Types the test password on the lock screen and presses Return until Skarn is unlocked: keys
/// that come before the lock screen's password field has the focus in Qt are lost, and nothing
/// tells the test when it has. A wrong (partial) password empties the field again.
fn unlock_with_password(s: &Session) {
    for _ in 0..5 {
        s.ctl().type_text(quickshell::TEST_PASSWORD);
        s.ctl().tap("Return");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if skarn_locked(s) == Some(false) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    panic!("the lock screen did not unlock\n{}", s.qs_log());
}

/// Waits until no layer surface of `namespace` is left.
fn wait_layer_gone(s: &Session, namespace: &str) {
    wait_until(&format!("{namespace} to close"), PATIENCE, || {
        (!s.ipc().layers().iter().any(|layer| layer.namespace == namespace)).then_some(())
    });
}

scenario! {
    /// Closing an overlay (the launcher, the wallpaper picker, the clipboard picker) destroys its
    /// layer surface and then commits the bare `wl_surface` with a null buffer; Smithay's layer
    /// size check, left on the surface, disconnected `qs` for that commit.
    fn qs_closing_an_overlay_keeps_the_shell() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        for (target, namespace) in [
            ("launcher", "quickshell-launcher"),
            ("wallpaper", "quickshell-wallpicker"),
            ("clipboard", "quickshell-clipboard"),
        ] {
            s.qs_call(target, "toggle", &[]);
            s.ipc().wait_for_layer(|layer| layer.namespace == namespace, PATIENCE);
            s.wait_idle();
            s.qs_call(target, "toggle", &[]);
            wait_layer_gone(&s, namespace);
            s.wait_idle();
            assert_shell_alive(&s);
        }
        Ok(())
    }
}

scenario! {
    /// At the unlock Qt destroys each lock surface and commits its bare `wl_surface` with a null
    /// buffer; Smithay's lock surface check, left on the surface, disconnected `qs` for that
    /// commit. Twice, so that the second lock reuses nothing the first left behind.
    fn qs_unlocking_keeps_the_shell() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        for _ in 0..2 {
            s.qs_call("lock", "lock", &[]);
            wait_until("the lock", PATIENCE, || (skarn_locked(&s) == Some(true)).then_some(()));
            s.wait_idle();
            unlock_with_password(&s);
            s.wait_idle();
            assert_shell_alive(&s);
            assert_eq!(s.qs_state()["locked"], false);
        }
        Ok(())
    }
}

scenario! {
    /// The clipboard picker opens at the pointer, here on the output that is not the focused one
    /// (`focus_follows_pointer = false`), and takes the keyboard: the focused output moves there
    /// from inside Smithay's report of the focus change, where Skarn asked the keyboard for its
    /// focus under the keyboard's own lock and froze.
    fn qs_the_clipboard_picker_on_the_other_output_takes_the_keyboard() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .config("[workspaces]\nfocus_follows_pointer = false\n")
            .quickshell()
            .start()?;
        s.require_ipc()?;
        let outputs = s.ipc().outputs();
        let second = outputs.iter().find(|o| o.name == "HEADLESS-2").expect("HEADLESS-2");
        s.ctl()
            .pointer_move(f64::from(second.logical.x + 400), f64::from(second.logical.y + 300));
        s.wait_idle();
        assert_eq!(focused_output(&s), "HEADLESS-1");

        s.qs_call("clipboard", "toggle", &[]);
        let picker = s.ipc().wait_for_layer(
            |layer| layer.namespace == "quickshell-clipboard" && layer.focused,
            PATIENCE,
        );
        assert_eq!(picker.output.as_deref(), Some("HEADLESS-2"), "{picker:?}");
        assert_eq!(focused_output(&s), "HEADLESS-2");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_layer_gone(&s, "quickshell-clipboard");
        s.wait_idle();
        assert_shell_alive(&s);
        Ok(())
    }
}

scenario! {
    /// The clock's calendar is a `PopupWindow` with `grabFocus` on the bar. Qt asks for the
    /// `xdg_popup` grab before `get_popup` names the bar as the popup's parent, and Skarn refused
    /// a grab without a parent: neither Esc nor a click elsewhere closed the calendar. Now Esc
    /// closes it, a click on a window closes it, and one opened by `qs ipc call` after a click on
    /// the bar grabs too.
    fn qs_a_bar_popup_grabs_the_keyboard_and_the_pointer() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let _under = s.solid_window("under", [0, 0, 255]);
        let window = s.wait_window(|w| w.app_id == "under" && w.visible && w.focused);
        let bar = s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
        let clock = (
            f64::from(bar.geometry.x + bar.geometry.width / 2),
            f64::from(bar.geometry.y + bar.geometry.height / 2),
        );
        s.wait_idle();

        // Esc closes it: the calendar has the keyboard.
        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_popup(&s, "");

        // A click on the window closes it, and the window has the keyboard again.
        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        s.wait_idle();
        let inside = (window.geometry.x + 20, window.geometry.y + 20);
        s.ctl().click(f64::from(inside.0), f64::from(inside.1));
        wait_popup(&s, "");
        s.wait_window(|w| w.app_id == "under" && w.focused);

        // Opened by the IPC after a click on the bar (away from the clock): it grabs too.
        s.ctl().click(clock.0 + 300.0, clock.1);
        s.wait_idle();
        s.qs_call("popup", "toggle", &["calendar"]);
        wait_popup(&s, "calendar");
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_popup(&s, "");
        let grabs = s.log().lines().filter(|line| line.contains("popup grab started")).count();
        assert_eq!(grabs, 3, "every calendar grabbed");
        assert_shell_alive(&s);
        Ok(())
    }
}

/*
 * The port's scenarios (04 §4.7, "The port"): QS-1…QS-15 and QS-19, S1.QS.6's
 */

/// The bar's height (`Theme.barHeight`).
const BAR: i32 = 34;
/// The bar over the port's plain background: `Theme.bar` (#202326 at 0.94) over #1b1e20.
const BAR_COLOUR: Rgb = Rgb(32, 35, 38);
/// A colour for wallpapers that no surface of the port has, so its panels show against it.
const WHITE: Rgb = Rgb(255, 255, 255);

/// Whether a pixel belongs to one of the port's dark surfaces (the bar, a popup, a panel) and
/// not to a bright wallpaper or window behind it, however the compositor blends.
fn dark(p: Rgb) -> bool {
    p.0 < 100 && p.1 < 100 && p.2 < 100
}

/// The port's bar on `output`.
fn bar_on(s: &Session, output: &str) -> Layer {
    s.ipc().wait_for_layer(
        |layer| layer.namespace == "quickshell-bar" && layer.output.as_deref() == Some(output),
        PATIENCE,
    )
}

/// The IPC's view of one output.
fn output(s: &Session, name: &str) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|o| o.name == name)
        .unwrap_or_else(|| panic!("no output {name}"))
}

/// A PNG of one colour in the session's directory.
fn solid_png(s: &Session, name: &str, colour: Rgb) -> std::path::PathBuf {
    let path = s.dirs().path().join(format!("{name}.png"));
    let pixels: Vec<u8> = std::iter::repeat_n([colour.0, colour.1, colour.2], 64 * 64)
        .flatten()
        .collect();
    Image::from_rgb8(64, 64, &pixels).save(&path).unwrap();
    path
}

/// Waits until `output` shows `colour` in a patch of its top-left corner, where no bar, popup or
/// toast of the port goes (the wallpaper, after its cross-fade).
fn wait_wallpaper(s: &Session, output: &str, colour: Rgb) {
    wait_until(&format!("the wallpaper {}", colour.hex()), PATIENCE, || {
        s.wait_idle();
        let patch = s.readback(output, Some(LogicalRect::new(20, 20, 40, 40)));
        patch.all_near(colour, 2).then_some(())
    });
}

/// Sets the port's wallpaper to one colour (every output) and waits until it shows.
fn set_wallpaper(s: &Session, colour: Rgb) {
    let png = solid_png(s, &format!("wallpaper-{}", &colour.hex()[1..]), colour);
    s.qs_call("wallpaper", "set", &[&png.to_string_lossy()]);
    for name in s.outputs().to_vec() {
        wait_wallpaper(s, &name, colour);
    }
}

/// The centre, in global logical coordinates, of the pixels near `colour` in `rect` of `output`
/// (logical, output-local), or `None` when there are none.
fn find_colour(s: &Session, output: &str, rect: LogicalRect, colour: Rgb) -> Option<(f64, f64)> {
    let image = s.readback(output, Some(rect));
    let scale = f64::from(image.width) / f64::from(rect.width);
    let (mut sx, mut sy, mut n) = (0.0, 0.0, 0.0);
    for y in 0..image.height {
        for x in 0..image.width {
            if image.pixel(x, y).near(colour, 8) {
                sx += f64::from(x);
                sy += f64::from(y);
                n += 1.0;
            }
        }
    }
    let origin = output_origin(s, output);
    (n > 0.0).then(|| {
        (
            origin.0 + f64::from(rect.x) + (sx / n + 0.5) / scale,
            origin.1 + f64::from(rect.y) + (sy / n + 0.5) / scale,
        )
    })
}

/// Where `output` sits in the global layout.
fn output_origin(s: &Session, name: &str) -> (f64, f64) {
    let out = output(s, name);
    (f64::from(out.logical.x), f64::from(out.logical.y))
}

/// The port's app for `id` in `qs_state().apps`.
fn app(state: &Value, id: &str) -> Option<Value> {
    state["apps"].as_array()?.iter().find(|a| a["id"] == id).cloned()
}

/// The processes of this session (by their `XDG_RUNTIME_DIR`) whose command line contains
/// `needle`, by process id.
fn session_processes(s: &Session, needle: &str) -> Vec<u32> {
    let run = s.dirs().run.clone().into_os_string();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&pid| {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let cmdline = String::from_utf8_lossy(&cmdline).replace('\0', " ");
            cmdline.contains(needle)
                && session::environ(pid)
                    .is_some_and(|env| env.get(std::ffi::OsStr::new("XDG_RUNTIME_DIR")) == Some(&run))
        })
        .collect()
}

/// Kills a process (SIGKILL).
fn kill(pid: u32) {
    if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
}

scenario! {
    /// QS-1: the port starts on Skarn, its IPC adapter delivers the first snapshot, and `qs`
    /// logs no QML error (apart from the services this session lacks).
    fn qs1_the_port_starts_cleanly() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        wait_until("ipcReady", PATIENCE, || (s.qs_state()["ipcReady"] == true).then_some(()));
        bar_on(&s, "HEADLESS-1");
        s.wait_idle();
        let log = s.qs_log();
        let problems = quickshell::log_problems(&log);
        assert!(problems.is_empty(), "{problems:#?}\n{log}");
        Ok(())
    }
}

scenario! {
    /// QS-2: the port under test is free of Hyprland (`Quickshell.Hyprland`, `hyprctl`), and
    /// Qt 6's `qmllint`, with the port's `qs.*` modules resolved through a scratch import tree,
    /// finds no error in any file: no syntax error, no failed import, no missing property, type
    /// mismatch or missing required property. Style warnings (unqualified access, and what
    /// Quickshell's own type files leave unresolved) are not errors.
    fn qs2_the_port_is_free_of_hyprland_and_lints() -> Result<(), Skip> {
        gate()?;
        let source = quickshell::port_source();
        let mut files = Vec::new();
        qml_files(&source, &mut files);
        assert!(files.iter().any(|f| f.ends_with("shell.qml")), "no port at {}", source.display());
        let hyprland = matching_lines(&source, |line| {
            line.contains("Quickshell.Hyprland") || line.contains("hyprctl") || hyprland_name(line)
        });
        assert!(hyprland.is_empty(), "Hyprland is still used:\n{}", hyprland.join("\n"));

        let qmllint = qt6_qmllint()?;
        let scratch = tempfile::tempdir().unwrap();
        let imports = scratch.path().join("imports");
        let tree = imports.join("qs");
        copy_qml_tree(&source, &tree);
        let mut errors = Vec::new();
        for file in &files {
            let relative = file.strip_prefix(&source).unwrap();
            let output = std::process::Command::new(&qmllint)
                .arg("-I")
                .arg(&imports)
                .args(["--json", "-"])
                .arg(relative)
                .current_dir(&tree)
                .env_clear()
                .envs(std::env::vars_os().filter(|(k, _)| k == "PATH" || k == "HOME" || k == "LANG"))
                .output()
                .expect("cannot run qmllint");
            let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
                panic!(
                    "qmllint {}: no JSON ({err}): {}",
                    relative.display(),
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            for warning in report["files"].as_array().into_iter().flatten().flat_map(|f| f["warnings"].as_array().into_iter().flatten()) {
                let id = warning["id"].as_str().unwrap_or_default();
                if QMLLINT_ERRORS.contains(&id) || warning["type"] == "critical" {
                    errors.push(format!(
                        "{}:{}:{}: {} [{id}]",
                        relative.display(),
                        warning["line"],
                        warning["column"],
                        warning["message"].as_str().unwrap_or_default()
                    ));
                }
            }
        }
        assert!(errors.is_empty(), "qmllint:\n{}", errors.join("\n"));
        Ok(())
    }
}

/// The `qmllint` categories QS-2 counts as errors: the file does not parse, an import fails, a
/// property, type or required property the code names does not exist or does not fit.
const QMLLINT_ERRORS: &[&str] = &[
    "syntax",
    "syntax.duplicate-ids",
    "import",
    "missing-property",
    "incompatible-type",
    "read-only-property",
    "required",
    "duplicated-name",
    "alias-cycle",
    "unresolved-alias",
];

/// Every `.qml` file under `dir` (`.git` left out).
fn qml_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        if path.is_dir() {
            qml_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "qml") {
            out.push(path);
        }
    }
}

/// The lines of the port's text files (QML, JavaScript, Python, shell) that `hit` flags, as
/// `path:line: text`.
fn matching_lines(dir: &std::path::Path, hit: impl Fn(&str) -> bool + Copy) -> Vec<String> {
    let mut out = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(Result::ok).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        if path.is_dir() {
            out.extend(matching_lines(&path, hit));
        } else if let Ok(text) = std::fs::read_to_string(&path) {
            for (n, line) in text.lines().enumerate() {
                if hit(line) {
                    out.push(format!("{}:{}: {line}", path.display(), n + 1));
                }
            }
        }
    }
    out
}

/// `Hyprland` followed by a capital letter or a dot (QS.4's grep, `Hyprland[A-Z.]`): a type or
/// module of Quickshell's Hyprland integration.
fn hyprland_name(line: &str) -> bool {
    line.match_indices("Hyprland").any(|(at, word)| {
        line[at + word.len()..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '.')
    })
}

/// Qt 6's `qmllint` (`/usr/bin/qmllint` may be Qt 5's, which reports nothing).
fn qt6_qmllint() -> Result<std::path::PathBuf, Skip> {
    let candidates = ["/usr/lib/qt6/bin/qmllint", "/usr/lib64/qt6/bin/qmllint"];
    if let Some(path) = candidates.iter().map(std::path::PathBuf::from).find(|p| p.is_file()) {
        return Ok(path);
    }
    for name in ["qmllint6", "qmllint-qt6", "qmllint"] {
        if let Some(path) = tools::which(name) {
            let version = std::process::Command::new(&path).arg("--version").output();
            if version.is_ok_and(|v| String::from_utf8_lossy(&v.stdout).contains(" 6.")) {
                return Ok(path);
            }
        }
    }
    Err(tools::skip("qmllint (Qt 6) not installed"))
}

/// Copies the port's QML directories to `tree` (the module `qs`) with a `qmldir` in each that
/// declares its files as the module `qs.<dir>`, singletons marked, as Quickshell does at run
/// time; `qmllint -I <parent of tree>` then resolves `import qs.common` and the rest.
fn copy_qml_tree(source: &std::path::Path, tree: &std::path::Path) {
    std::fs::create_dir_all(tree).unwrap();
    for entry in std::fs::read_dir(source).unwrap().filter_map(Result::ok) {
        let path = entry.path();
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        if path.is_file() {
            std::fs::copy(&path, tree.join(&name)).unwrap();
            continue;
        }
        let dir = tree.join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let mut qmldir = format!("module qs.{}\n", name.to_string_lossy());
        let mut files: Vec<_> = std::fs::read_dir(&path).unwrap().filter_map(Result::ok).collect();
        files.sort_by_key(|file| file.file_name());
        for file in files {
            let file_path = file.path();
            if !file_path.is_file() {
                continue;
            }
            std::fs::copy(&file_path, dir.join(file.file_name())).unwrap();
            if file_path.extension().is_some_and(|ext| ext == "qml") {
                let text = std::fs::read_to_string(&file_path).unwrap_or_default();
                let stem = file_path.file_stem().unwrap().to_string_lossy().into_owned();
                let singleton = text.lines().any(|line| line.trim() == "pragma Singleton");
                let kind = if singleton { "singleton " } else { "" };
                qmldir.push_str(&format!("{kind}{stem} 1.0 {stem}.qml\n"));
            }
        }
        std::fs::write(dir.join("qmldir"), qmldir).unwrap();
    }
}

scenario! {
    /// QS-3: the bar is one edge-to-edge strip along the bottom of the output (the user's DP-1:
    /// 3840x2160 at scale 1.5, so 2560x1440 logical), 34 px high with an exclusive zone of 34,
    /// in the bar's colour; a maximized window ends where the bar begins.
    fn qs3_the_bar_is_an_edge_to_edge_bar_at_the_bottom() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let bar = bar_on(&s, "HEADLESS-1");
        let geometry = (bar.geometry.x, bar.geometry.y, bar.geometry.width, bar.geometry.height);
        assert_eq!(geometry, (0, 1440 - BAR, 2560, BAR), "{bar:?}");
        assert_eq!(bar.exclusive_zone, BAR, "{bar:?}");
        assert!(bar.anchor.bottom && bar.anchor.left && bar.anchor.right && !bar.anchor.top, "{bar:?}");
        let out = wait_until("the bar's exclusive zone", PATIENCE, || {
            let out = output(&s, "HEADLESS-1");
            (out.work_area.height == 1440 - BAR).then_some(out)
        });
        assert_eq!(out.work_area.y, 0, "{out:?}");

        s.park_pointer();
        s.wait_idle();
        // Away from the clock, the tasks and the tray.
        let strip = s.readback("HEADLESS-1", Some(LogicalRect::new(1500, 1440 - 20, 200, 6)));
        assert!(strip.fraction(|p| p.near(BAR_COLOUR, 4)) > 0.9, "{}", strip.describe());

        let _tall = s.solid_window_with("tall", [255, 0, 0], &["--maximized"]);
        let tall = s.wait_window(|w| w.app_id == "tall" && w.maximized && w.visible);
        let tall = wait_until("the maximized window to fill the work area", PATIENCE, || {
            s.ipc()
                .windows()
                .into_iter()
                .find(|w| w.id == tall.id && w.frame.y + w.frame.height == 1440 - BAR)
        });
        assert_eq!(tall.frame.y, 0, "{tall:?}");
        Ok(())
    }
}

scenario! {
    /// QS-4: two windows of one app and one of another make two taskbar apps, the first with
    /// both windows; closing one updates the bar within 100 ms of Skarn announcing it; and a
    /// click on an app that has no focused window focuses its most recently focused window
    /// (`focus_seq`), not its newest.
    fn qs4_tasks_group_windows_by_app() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.ipc().require_events()?;
        let _first = s.solid_window_with("twin", [255, 0, 0], &["--icon-colour", "ff00ff", "--size", "300x200"]);
        let first = s.wait_window(|w| w.app_id == "twin" && w.visible);
        let mut second = s.solid_window_with("twin", [255, 0, 0], &["--icon-colour", "ff00ff", "--size", "300x200"]);
        let twin_b = s.wait_window(|w| w.app_id == "twin" && w.id != first.id && w.visible);
        let _solo = s.solid_window_with("solo", [0, 255, 0], &["--icon-colour", "00ffff", "--size", "300x200"]);
        let solo = s.wait_window(|w| w.app_id == "solo" && w.visible);

        let state = wait_until("two apps in the taskbar", PATIENCE, || {
            let state = s.qs_state();
            let twin = app(&state, "twin")?;
            (state["apps"].as_array()?.len() == 2 && twin["windows"].as_array()?.len() == 2 && app(&state, "solo").is_some())
                .then_some(state)
        });
        let ids: Vec<Value> = app(&state, "twin").unwrap()["windows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].clone())
            .collect();
        assert!(ids.contains(&json!(first.id)) && ids.contains(&json!(twin_b.id)), "{state}");
        assert_eq!(app(&state, "solo").unwrap()["windows"][0]["id"], json!(solo.id), "{state}");

        // The older twin was focused last among the twins; then solo takes the focus.
        s.ipc().action(json!({ "focus-window": { "id": first.id } })).expect("focus-window");
        s.wait_window(|w| w.id == first.id && w.focused);
        s.ipc().action(json!({ "focus-window": { "id": solo.id } })).expect("focus-window");
        s.wait_window(|w| w.id == solo.id && w.focused);
        s.park_pointer();
        s.wait_idle();
        let bar = bar_on(&s, "HEADLESS-1");
        let (x, y) = wait_until("the twin's icon in the bar", PATIENCE, || {
            find_colour(
                &s,
                "HEADLESS-1",
                LogicalRect::new(0, bar.geometry.y, 1000, BAR),
                Rgb(255, 0, 255),
            )
        });
        s.ctl().click(x, y);
        let focused = s.wait_window(|w| w.app_id == "twin" && w.focused);
        assert_eq!(focused.id, first.id, "the click focused the newest twin, not the latest focused one");
        s.park_pointer();

        // Closing the newer twin: the bar has one twin window left within 100 ms of Skarn's
        // `window-closed` (the shell debounces rebuilds by 16 ms).
        let mark = s.ipc().mark();
        second.send_line("quit");
        s.ipc().wait_for_after(mark, |e| e["event"] == "window-closed" && e["id"] == json!(twin_b.id), PATIENCE);
        let closed_at = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(100).saturating_sub(closed_at.elapsed()));
        let state = s.qs_state();
        let twin = app(&state, "twin").unwrap_or_else(|| panic!("{state}"));
        assert_eq!(twin["windows"].as_array().unwrap().len(), 1, "not updated within 100 ms: {state}");
        assert_eq!(twin["windows"][0]["id"], json!(first.id), "{state}");
        Ok(())
    }
}

scenario! {
    /// QS-5: every window is joined to its wlr-foreign-toplevel handle (the source of live
    /// previews), two windows with the same app id and title included; the task's hover
    /// preview shows the windows' pixels above the bar.
    fn qs5_windows_join_their_toplevels_and_preview() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let _a = s.solid_window_with("same", [255, 0, 0], &["--icon-colour", "ff00ff", "--size", "400x300"]);
        s.wait_window(|w| w.app_id == "same" && w.visible);
        let _b = s.solid_window_with("same", [255, 0, 0], &["--icon-colour", "ff00ff", "--size", "400x300"]);
        let _c = s.solid_window_with("other", [0, 0, 255], &["--size", "400x300"]);
        wait_until("every window joined to a toplevel", PATIENCE, || {
            let state = s.qs_state();
            let windows: Vec<Value> = state["apps"]
                .as_array()?
                .iter()
                .flat_map(|a| a["windows"].as_array().cloned().unwrap_or_default())
                .collect();
            (windows.len() == 3 && windows.iter().all(|w| w["toplevel"] == true)).then_some(())
        });

        s.park_pointer();
        s.wait_idle();
        let bar = bar_on(&s, "HEADLESS-1");
        let (x, _) = wait_until("the task's icon in the bar", PATIENCE, || {
            find_colour(&s, "HEADLESS-1", LogicalRect::new(0, bar.geometry.y, 1000, BAR), Rgb(255, 0, 255))
        });
        // The windows are centred on the output, far from the preview, which opens above the
        // task's button at the left of the bar.
        let area = LogicalRect::new(0, bar.geometry.y - 500, (x as i32 + 400).min(1000), 500);
        let red = |image: &Image| image.pixels().filter(|p| p.near(Rgb(255, 0, 0), 12)).count();
        assert_eq!(red(&s.readback("HEADLESS-1", Some(area))), 0, "red above the bar before the preview");
        s.qs_call("popup", "toggle", &["task:same"]);
        wait_until("the preview's red pixels above the bar", PATIENCE, || {
            s.wait_idle();
            (red(&s.readback("HEADLESS-1", Some(area))) > 1000).then_some(())
        });
        assert_eq!(s.qs_state()["popup"], "task:same");
        Ok(())
    }
}

scenario! {
    /// QS-6: a window's own icon, an xdg-toplevel-icon buffer or an X11 `_NET_WM_ICON`, reaches
    /// the taskbar as the `file://` PNG Skarn wrote, in the client's colour.
    fn qs6_window_icons_reach_the_taskbar() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().xwayland().quickshell().start()?;
        s.require_ipc()?;
        let _wayland = s.solid_window_with("iconic", [255, 0, 0], &["--icon-colour", "00ff00"]);
        let _x11 = s.spawn(&["e2e-x11-window", "--class", "x11iconic", "--icon-colour", "0000ff"]);
        for (app_id, colour) in [("iconic", Rgb(0, 255, 0)), ("x11iconic", Rgb(0, 0, 255))] {
            let url = wait_until(&format!("{app_id}'s icon"), PATIENCE, || {
                let state = s.qs_state();
                let icon = app(&state, app_id)?["windows"][0]["icon"].as_str()?.to_owned();
                icon.starts_with("file:///").then_some(icon)
            });
            let path = std::path::Path::new(url.strip_prefix("file://").unwrap());
            let icon = Image::load(path).unwrap_or_else(|err| panic!("{app_id}: {err}"));
            assert!(icon.width >= 32 && icon.height >= 32, "{app_id}: {}x{}", icon.width, icon.height);
            let centre = icon.pixel(icon.width / 2, icon.height / 2);
            assert!(centre.near(colour, 2), "{app_id}: {} is {}, not {}", url, centre.hex(), colour.hex());
        }
        Ok(())
    }
}

scenario! {
    /// QS-7: a click on the clock opens the calendar above it and `popup` in the port's state
    /// follows; Esc closes it; a click elsewhere (a window) closes it.
    fn qs7_the_clock_opens_the_calendar_above_it() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        set_wallpaper(&s, WHITE);
        let _window = s.solid_window_with("elsewhere", [255, 0, 0], &["--size", "400x300"]);
        let window = s.wait_window(|w| w.app_id == "elsewhere" && w.visible);
        let bar = bar_on(&s, "HEADLESS-1");
        let clock = (1280.0, f64::from(bar.geometry.y + BAR / 2));
        // A patch just above the bar, centred on the clock, inside the calendar when it is open.
        let above = LogicalRect::new(1280 - 40, bar.geometry.y - 40, 80, 25);
        let shows = |dark_patch: bool| {
            wait_until(if dark_patch { "the calendar above the clock" } else { "no calendar" }, PATIENCE, || {
                s.park_pointer();
                s.wait_idle();
                let patch = s.readback("HEADLESS-1", Some(above));
                let ok = if dark_patch { patch.fraction(dark) > 0.95 } else { patch.all_near(WHITE, 2) };
                ok.then_some(())
            })
        };
        shows(false);

        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        shows(true);
        s.ctl().tap("Escape");
        wait_popup(&s, "");
        shows(false);

        s.ctl().click(clock.0, clock.1);
        wait_popup(&s, "calendar");
        shows(true);
        s.ctl()
            .click(f64::from(window.geometry.x + 20), f64::from(window.geometry.y + 20));
        wait_popup(&s, "");
        shows(false);
        Ok(())
    }
}

scenario! {
    /// QS-8: a notification sent on the session's bus shows as a toast in the bottom-right
    /// corner of the focused output, above the bar; with a fullscreen window on that output the
    /// port knows it (`fullscreenOnFocusedOutput`) and shows no toast.
    fn qs8_toasts_sit_above_the_bar_and_yield_to_fullscreen() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("notify-send")?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        set_wallpaper(&s, WHITE);
        let notify = |summary: &str| {
            let mut client = s.spawn(&["notify-send", "--expire-time=60000", summary, "from skarn-e2e"]);
            let status = client.wait_exit(PATIENCE).expect("notify-send did not finish");
            assert!(status.success(), "notify-send failed:\n{}", client.log());
        };
        notify("first");
        let toast = s.ipc().wait_for_layer(
            |l| l.namespace == "quickshell-toast" && l.geometry.width > 0 && l.geometry.height > 20,
            PATIENCE,
        );
        assert_eq!(toast.output.as_deref(), Some("HEADLESS-1"), "{toast:?}");
        let (right, bottom) = (toast.geometry.x + toast.geometry.width, toast.geometry.y + toast.geometry.height);
        assert!((2560 - 12..=2560).contains(&right), "not at the right edge: {toast:?}");
        assert!((1440 - BAR - 12..=1440 - BAR).contains(&bottom), "not just above the bar: {toast:?}");
        assert!(toast.geometry.height > 20, "{toast:?}");
        // No `wait_idle` here: the toast's progress bar animates for as long as it shows.
        s.park_pointer();
        wait_until("the toast's panel", PATIENCE, || {
            let rect = LogicalRect::new(toast.geometry.x + 4, toast.geometry.y + 4, toast.geometry.width - 8, toast.geometry.height - 8);
            (s.readback("HEADLESS-1", Some(rect)).fraction(dark) > 0.5).then_some(())
        });

        let _full = s.solid_window_with("full", [255, 0, 0], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.focused);
        wait_until("fullscreenOnFocusedOutput", PATIENCE, || {
            (s.qs_state()["fullscreenOnFocusedOutput"] == true).then_some(())
        });
        notify("second");
        wait_until("the second toast in the port", PATIENCE, || {
            (s.qs_state()["toasts"].as_u64() >= Some(1)).then_some(())
        });
        wait_until("no toast over the fullscreen window", PATIENCE, || {
            (!s.ipc().layers().iter().any(|l| l.namespace == "quickshell-toast")).then_some(())
        });
        s.park_pointer();
        s.wait_idle();
        let corner = s.readback("HEADLESS-1", Some(LogicalRect::new(2560 - 390, 1440 - 200, 380, 190)));
        assert!(corner.all_near(Rgb(255, 0, 0), 1), "{}", corner.describe());
        Ok(())
    }
}

/// Restarts the port's `qs` with extra environment variables (the port's test knobs); the
/// returned client is it (killed when dropped), and `Session::qs_log` no longer covers it.
fn restart_qs_with(s: &Session, env: &[(&str, &str)]) -> Client {
    s.stop_qs();
    let qs = s.spawn_with(&["qs", "-c", "skarn"], env);
    let session_env: dirs::Env = s.env().into_iter().collect();
    quickshell::wait_ready(&session_env).unwrap_or_else(|err| panic!("qs did not start: {err}\n{}", qs.log()));
    qs
}

/// The outputs' power states as the IPC reports them (`"on"`, `"off"`).
fn powers(s: &Session) -> Vec<String> {
    let reply = s
        .ipc()
        .request("outputs", Value::Null)
        .expect("the outputs query failed");
    reply["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["power"].as_str().unwrap_or_default().to_owned())
        .collect()
}

scenario! {
    /// QS-9: with the port's idle timeouts shortened (`QS_SKARN_LOCK_AFTER=2`,
    /// `QS_SKARN_DPMS_AFTER=4`) the session locks after about 2 s without input, hiding every
    /// window, and the outputs power off after about 4 s; a key wakes them; a wrong password
    /// keeps the lock and the test password (the copy's test PAM, 04 TD12) unlocks it.
    fn qs9_idle_locks_powers_off_and_unlocks_with_the_password() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let _red = s.solid_window("secret", [255, 0, 0]);
        s.wait_window(|w| w.app_id == "secret" && w.visible);
        let qs = restart_qs_with(&s, &[("QS_SKARN_LOCK_AFTER", "2"), ("QS_SKARN_DPMS_AFTER", "4")]);
        let idle_since = std::time::Instant::now();
        s.park_pointer();

        wait_until("the idle lock", PATIENCE, || (skarn_locked(&s) == Some(true)).then_some(()));
        let locked_after = idle_since.elapsed();
        assert!(locked_after >= std::time::Duration::from_millis(1500), "locked after {locked_after:?}");
        let screen = s.readback("HEADLESS-1", None);
        let red = screen.pixels().filter(|p| p.near(Rgb(255, 0, 0), 8)).count();
        assert_eq!(red, 0, "the window shows through the lock: {}", screen.describe());

        wait_until("the outputs to power off", PATIENCE, || {
            powers(&s).iter().all(|p| p == "off").then_some(())
        });
        assert!(idle_since.elapsed() >= std::time::Duration::from_millis(3500));
        s.ctl().tap("Shift_L");
        wait_until("a key to wake the outputs", PATIENCE, || {
            powers(&s).iter().all(|p| p == "on").then_some(())
        });
        assert_eq!(skarn_locked(&s), Some(true), "waking unlocked the session");

        // A wrong password: PAM answers at once (pam_exec), and the session stays locked.
        s.ctl().type_text("not-the-password");
        s.ctl().tap("Return");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while std::time::Instant::now() < deadline {
            assert_eq!(skarn_locked(&s), Some(true), "a wrong password unlocked the session");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for _ in 0..5 {
            s.ctl().type_text(quickshell::TEST_PASSWORD);
            s.ctl().tap("Return");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline && skarn_locked(&s) != Some(false) {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            if skarn_locked(&s) == Some(false) {
                break;
            }
        }
        assert_eq!(skarn_locked(&s), Some(false), "the test password did not unlock\n{}", qs.log());
        Ok(())
    }
}

scenario! {
    /// QS-10: the clipboard picker (`Super+C`, as the user binds it) opens at the pointer on the
    /// output the pointer is on: with the pointer at (500, 300) of the second output its panel's
    /// corner is at (512, 312) there. Choosing an older entry puts it back on the clipboard.
    fn qs10_the_clipboard_picker_opens_at_the_pointer_and_restores_entries() -> Result<(), Skip> {
        gate()?;
        tools::require_tools(&["wl-copy", "wl-paste", "cliphist", "python3"])?;
        let s = SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .bind("Super+C", r#"{ spawn = "qs -c skarn ipc call clipboard toggle" }"#)
            .quickshell()
            .start()?;
        s.require_ipc()?;
        set_wallpaper(&s, WHITE);
        let paste = || {
            let mut client = s.spawn(&["wl-paste", "--no-newline"]);
            client.wait_exit(PATIENCE).filter(|status| status.success()).map(|_| client.log())
        };
        let history = || {
            let mut client = s.spawn(&["cliphist", "list"]);
            client.wait_exit(PATIENCE);
            client.log()
        };
        let _watch = s.spawn(&["wl-paste", "--watch", "cliphist", "store"]);
        let mut copies = Vec::new();
        for text in ["skarn-e2e-older", "skarn-e2e-newer"] {
            copies.push(s.spawn(&["wl-copy", "--foreground", text]));
            wait_until(&format!("{text} in the history"), PATIENCE, || history().contains(text).then_some(()));
        }
        assert_eq!(paste().as_deref(), Some("skarn-e2e-newer"));

        let second = output(&s, "HEADLESS-2");
        let (ox, oy) = (second.logical.x, second.logical.y);
        s.ctl().pointer_move(f64::from(ox + 500), f64::from(oy + 300));
        s.wait_idle();
        s.ctl().tap("Super+C");
        let picker = s.ipc().wait_for_layer(
            |layer| layer.namespace == "quickshell-clipboard" && layer.focused,
            PATIENCE,
        );
        assert_eq!(picker.output.as_deref(), Some("HEADLESS-2"), "{picker:?}");
        // The panel's top-left corner, output-local: dark just inside, the wallpaper just out.
        let (px, py) = (512, 312);
        wait_until("the picker's panel at (512, 312)", PATIENCE, || {
            s.wait_idle();
            let inside_left = s.readback("HEADLESS-2", Some(LogicalRect::new(px + 3, py + 100, 6, 200)));
            let outside_left = s.readback("HEADLESS-2", Some(LogicalRect::new(px - 9, py + 100, 6, 200)));
            let inside_top = s.readback("HEADLESS-2", Some(LogicalRect::new(px + 100, py + 3, 200, 6)));
            let outside_top = s.readback("HEADLESS-2", Some(LogicalRect::new(px + 100, py - 9, 200, 6)));
            (inside_left.fraction(dark) == 1.0
                && inside_top.fraction(dark) == 1.0
                && outside_left.all_near(WHITE, 2)
                && outside_top.all_near(WHITE, 2))
            .then_some(())
        });

        // Filter to the older entry and take it (keys typed before the list has loaded do
        // nothing, so the Enter is repeated until the picker closes).
        s.ctl().type_text("older");
        wait_until("the picker to take the entry", PATIENCE, || {
            s.ctl().tap("Return");
            std::thread::sleep(std::time::Duration::from_millis(100));
            (!s.ipc().layers().iter().any(|l| l.namespace == "quickshell-clipboard")).then_some(())
        });
        wait_until("the older entry back on the clipboard", PATIENCE, || {
            (paste().as_deref() == Some("skarn-e2e-older")).then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// QS-11: the overlays (here the launcher) open on the output Skarn's IPC reports focused.
    fn qs11_overlays_open_on_the_focused_output() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .config("[workspaces]\nfocus_follows_pointer = false\n")
            .quickshell()
            .start()?;
        s.require_ipc()?;
        for name in ["HEADLESS-2", "HEADLESS-1"] {
            s.ipc().action(json!({ "focus-output": { "output": name } })).expect("focus-output");
            wait_until(&format!("{name} focused in the port"), PATIENCE, || {
                (focused_output(&s) == name && s.qs_state()["focusedOutput"] == name).then_some(())
            });
            s.qs_call("launcher", "toggle", &[]);
            let launcher = s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-launcher", PATIENCE);
            assert_eq!(launcher.output.as_deref(), Some(name), "{launcher:?}");
            s.wait_idle();
            s.qs_call("launcher", "toggle", &[]);
            wait_layer_gone(&s, "quickshell-launcher");
        }
        Ok(())
    }
}

scenario! {
    /// QS-12: the workspace pills follow `Super+2`, and the mouse wheel over them switches
    /// workspaces (a notch up: the previous one).
    fn qs12_the_workspace_pills_follow_and_switch() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let _w = s.solid_window("on-one", [255, 0, 0]);
        s.wait_window(|w| w.app_id == "on-one" && w.visible);
        let active = |s: &Session| -> Option<String> {
            let state = s.qs_state();
            let screen = state["workspaces"].as_array()?.iter().find(|w| w["screen"] == "HEADLESS-1")?.clone();
            let pill = screen["windowsets"].as_array()?.iter().find(|w| w["active"] == true)?.clone();
            pill["name"].as_str().map(str::to_owned)
        };
        wait_until("pill 1 active", PATIENCE, || (active(&s).as_deref() == Some("1")).then_some(()));
        s.ctl().tap("Super+2");
        wait_until("pill 2 active", PATIENCE, || (active(&s).as_deref() == Some("2")).then_some(()));
        let state = s.qs_state();
        let names: Vec<&str> = state["workspaces"][0]["windowsets"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["name"].as_str())
            .collect();
        assert_eq!(names, ["1", "2"], "{state}");

        // The pills start after the launcher button (4 px margin, 32 px, 8 px spacing).
        let bar = bar_on(&s, "HEADLESS-1");
        s.ctl().pointer_move(48.0, f64::from(bar.geometry.y + BAR / 2));
        s.wait_idle();
        s.ctl().axis(-15.0, 0.0, Some(-120));
        wait_until("pill 1 active after the wheel", PATIENCE, || (active(&s).as_deref() == Some("1")).then_some(()));
        wait_until("workspace 1 shown", PATIENCE, || {
            (output(&s, "HEADLESS-1").active_workspace.as_deref() == Some("1")).then_some(())
        });
        Ok(())
    }
}

scenario! {
    /// QS-13: do-not-disturb is written to the port's state directory and survives a restart
    /// of `qs`.
    fn qs13_do_not_disturb_survives_a_restart() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        assert_eq!(s.qs_state()["dnd"], false);
        s.qs_call("notifications", "dnd", &[]);
        wait_until("dnd on", PATIENCE, || (s.qs_state()["dnd"] == true).then_some(()));
        let file = wait_until("the dnd file in the state directory", PATIENCE, || {
            find_file(&s.dirs().state, "dnd").filter(|path| std::fs::read_to_string(path).is_ok_and(|t| t.trim() == "on"))
        });
        assert!(file.starts_with(&s.dirs().state), "{}", file.display());
        s.stop_qs();
        s.start_qs();
        assert_eq!(s.qs_state()["dnd"], true, "dnd was lost at the restart");
        Ok(())
    }
}

/// The first file named `name` under `dir`.
fn find_file(dir: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if entry.file_name() == name {
            return Some(path);
        }
    }
    None
}

scenario! {
    /// QS-14: when the port's `skarn msg … event-stream` child dies, `ipcReady` goes false and
    /// the adapter reconnects, ready again within 3 s.
    fn qs14_the_ipc_adapter_reconnects() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        wait_until("ipcReady", PATIENCE, || (s.qs_state()["ipcReady"] == true).then_some(()));
        let streams = session_processes(&s, "event-stream");
        assert_eq!(streams.len(), 1, "the port's event stream: {streams:?}");
        kill(streams[0]);
        wait_until("ipcReady false", PATIENCE, || (s.qs_state()["ipcReady"] == false).then_some(()));
        let dropped = std::time::Instant::now();
        wait_until("ipcReady again", PATIENCE, || (s.qs_state()["ipcReady"] == true).then_some(()));
        let back = dropped.elapsed();
        assert!(back <= std::time::Duration::from_secs(3), "ready again after {back:?}");
        let again = session_processes(&s, "event-stream");
        assert!(again.len() == 1 && again[0] != streams[0], "{again:?}");
        Ok(())
    }
}

scenario! {
    /// QS-15: the media keys' handler (`qs ipc call media playPause`) reaches an MPRIS player
    /// on the session's bus. The port toggles through `Play`/`Pause` as the player's state says
    /// (Quickshell's `togglePlaying`), so a paused player is sent `Play`.
    fn qs15_media_keys_reach_the_player() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        let player = services::FakeService::mpris(s.bus_address(), "skarne2e", "A Track", false);
        // The port finds the player asynchronously: until it has, the call does nothing.
        let call = wait_until("the player to be sent Play", PATIENCE, || {
            s.qs_call("media", "playPause", &[]);
            std::thread::sleep(std::time::Duration::from_millis(200));
            player.calls().into_iter().find(|c| c == "Play" || c == "PlayPause")
        });
        assert_eq!(call, "Play", "{:?}", player.calls());
        Ok(())
    }
}

scenario! {
    /// QS-19: `qs ipc call wallpaper set <png>` cross-fades the background to the image, and the
    /// wallpaper is back after `qs` restarts (the state directory).
    fn qs19_the_wallpaper_is_set_and_remembered() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        let green = Rgb(0, 200, 0);
        set_wallpaper(&s, green);
        assert!(s.qs_state()["wallpaper"].as_str().is_some_and(|p| p.ends_with(".png")));
        s.stop_qs();
        wait_layer_gone(&s, "quickshell-background");
        s.wait_idle();
        let bare = s.readback("HEADLESS-1", Some(LogicalRect::new(20, 20, 40, 40)));
        assert!(!bare.all_near(green, 2), "the wallpaper outlived qs");
        s.start_qs();
        wait_wallpaper(&s, "HEADLESS-1", green);
        Ok(())
    }
}

/*
 * The control centre and its power menu (S1.QS.7): QS-16, QS-17
 */

/// Restarts `qs` with test seams in its environment (04 §2.21: `QS_SKARN_WEATHER_URL`,
/// `QS_SKARN_GPU_STATS`, `QS_SKARN_POWER_DRYRUN`), after `edit` has changed the installed
/// port. The returned client is the new `qs` (its log is [`Client::log`], not
/// [`Session::qs_log`]); dropping it stops `qs`.
fn restart_qs(s: &Session, env: &[(&str, &str)], edit: impl FnOnce(&std::path::Path)) -> Client {
    s.stop_qs();
    edit(s.qs_config().expect("the session runs qs"));
    let qs = s.spawn_with(&["qs", "-c", "skarn"], env);
    let env: skarn_e2e::dirs::Env = s.env().into_iter().collect();
    quickshell::wait_ready(&env).unwrap_or_else(|err| panic!("qs did not start again: {err}\n{}", qs.log()));
    qs
}

/// The port's `controlCentre` debug field.
fn control_centre(s: &Session) -> Value {
    s.qs_state()["controlCentre"].clone()
}

/// A point of the open control centre, `[x, y]` in its own coordinates, as a JSON pair.
fn point(value: &Value) -> Option<(f64, f64)> {
    Some((value.get(0)?.as_f64()?, value.get(1)?.as_f64()?))
}

/// Opens the control centre with the IPC and finds it on screen: Wayland tells no client where
/// its popup is, so the pointer goes to a spot the popup covers (just above the bar's right
/// end) and the port reports where that is in the popup. Returns what to add to a point of the
/// popup (`controlCentre.geometry`) to get a global one.
fn open_control_centre(s: &Session, qs: &Client) -> (f64, f64) {
    // Qt makes a grabbing popup only for a window that had input (as a user's shell has had), so
    // a click on an empty stretch of the bar comes first.
    let bar = s
        .ipc()
        .wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
    s.ctl().click(
        f64::from(bar.geometry.x) + f64::from(bar.geometry.width) * 0.7,
        f64::from(bar.geometry.y + bar.geometry.height / 2),
    );
    s.wait_idle();
    s.qs_call("controlcentre", "toggle", &[]);
    wait_popup(s, "controlcentre");
    // No wait for idle outputs while it is open: its clock ring moves all the time.
    let spot = (
        f64::from(bar.geometry.x + bar.geometry.width - 150),
        f64::from(bar.geometry.y - 60),
    );
    s.ctl().pointer_move(spot.0, spot.1);
    let inside = wait_until("the pointer over the control centre", PATIENCE, || {
        point(&control_centre(s)["geometry"]["pointer"])
    });
    let offset = (spot.0 - inside.0, spot.1 - inside.1);
    // It opened above the bar.
    let size = point(&control_centre(s)["geometry"]["size"]).expect("no size in the debug state");
    assert!(
        offset.1 + size.1 <= f64::from(bar.geometry.y) + 0.5,
        "the control centre ({offset:?}, {size:?}) is not above the bar {:?}\n{}",
        bar.geometry,
        qs.log()
    );
    offset
}

/// Clicks the control centre's `target` (`power`, `playPause`).
fn click_in_control_centre(s: &Session, offset: (f64, f64), target: &str) {
    let at = point(&control_centre(s)["geometry"][target]).unwrap_or_else(|| panic!("no {target} button shown"));
    s.ctl().click(offset.0 + at.0, offset.1 + at.1);
}

/// Today as the port's clock card writes it: `(HH:mm, dd/MM/yyyy, "26th September 2026")`,
/// from `date` in the C locale (the card writes English whatever the locale).
fn today() -> (String, String, String) {
    let out = std::process::Command::new("date")
        .arg("+%H:%M|%d/%m/%Y|%-d|%B|%Y")
        .env("LC_ALL", "C")
        .output()
        .expect("cannot run date");
    let text = String::from_utf8(out.stdout).unwrap();
    let fields: Vec<&str> = text.trim().split('|').collect();
    let day: u32 = fields[2].parse().unwrap();
    let suffix = match (day % 100, day % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    (
        fields[0].to_owned(),
        fields[1].to_owned(),
        format!("{day}{suffix} {} {}", fields[3], fields[4]),
    )
}

scenario! {
    /// QS-16: the control centre opens above the bar with the IPC; the weather card shows the
    /// fixture's forecast for the place in settings.json, over the fixture condition's
    /// background; the clock card shows today; the player shows two tabs with the playing player
    /// first and selected, and its play/pause button reaches that player; the GPU dials read the
    /// test command's numbers.
    fn qs_16_control_centre() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let first = services::FakeService::mpris(s.bus_address(), "first", "Paused Song", false);
        let second = services::FakeService::mpris(s.bus_address(), "second", "Playing Song", true);
        let fixture = format!("file://{}/fixtures/open-meteo.json", env!("CARGO_MANIFEST_DIR"));
        let qs = restart_qs(
            &s,
            &[
                ("QS_SKARN_WEATHER_URL", &fixture),
                ("QS_SKARN_GPU_STATS", "printf '42,1024,32768\\n'; exec sleep 60"),
            ],
            |port| {
                let path = port.join("settings.json");
                let mut settings: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
                settings["weather"] = json!({
                    "place": "Fixture Town",
                    "latitude": 59.33,
                    "longitude": 18.07,
                    "units": "celsius"
                });
                std::fs::write(&path, settings.to_string()).unwrap();
            },
        );

        let offset = open_control_centre(&s, &qs);
        let cc = control_centre(&s);
        assert_eq!(cc["open"], true, "{cc}");

        // The weather: the fixture's numbers, rounded as the card shows them.
        let weather = wait_until("the fixture's weather", PATIENCE, || {
            let weather = control_centre(&s)["weather"].clone();
            (weather["temperature"] == 12).then_some(weather)
        });
        assert_eq!(weather["place"], "Fixture Town", "{weather}");
        assert_eq!(weather["high"], 15, "{weather}");
        assert_eq!(weather["low"], 9, "{weather}");
        assert_eq!(weather["humidity"], 81, "{weather}");
        assert_eq!(weather["background"], "rain", "{weather}");
        let hours = weather["hours"].as_array().expect("no hours");
        assert_eq!(hours.len(), 24, "{weather}");
        // From the current hour (14:00, 14.8°) on: 00:00 the next day is the tenth.
        assert_eq!(hours[0], 15, "{weather}");
        assert_eq!(hours[10], 9, "{weather}");

        // The clock: today, and the date written out (around a minute's turn, either side).
        let before = today();
        let clock = control_centre(&s)["clock"].clone();
        let after = today();
        let now = |t: &(String, String, String)| json!({ "time": t.0, "date": t.1, "long": t.2 });
        assert!(clock == now(&before) || clock == now(&after), "{clock} is not {before:?}");

        // The player: two tabs, the playing one first and selected; play/pause reaches it.
        let media = wait_until("both players", PATIENCE, || {
            let media = control_centre(&s)["media"].clone();
            (media["players"].as_array().map(Vec::len) == Some(2)).then_some(media)
        });
        assert_eq!(media["players"], json!(["second", "first"]), "{media}");
        assert_eq!(media["selected"], "second", "{media}");
        click_in_control_centre(&s, offset, "playPause");
        // Quickshell sends Pause to a playing player (it has no PlayPause of its own).
        wait_until("play/pause on the playing player", PATIENCE, || {
            second.calls().into_iter().find(|call| call == "Pause" || call == "PlayPause")
        });
        let toggles = ["Play", "Pause", "PlayPause"];
        assert!(
            !first.calls().iter().any(|call| toggles.contains(&call.as_str())),
            "{:?}",
            first.calls()
        );

        // The system monitor: the test command's GPU line (1024 of 32768 MiB is 3 %).
        let stats = wait_until("the GPU dials", PATIENCE, || {
            let stats = control_centre(&s)["stats"].clone();
            (stats["gpu"] == 42).then_some(stats)
        });
        assert_eq!(stats["vram"], 3, "{stats}");
        assert!(stats["cpu"].is_number() || stats["cpu"].is_null(), "{stats}");
        assert!(stats["ram"].as_f64().is_some_and(|ram| ram > 0.0 && ram <= 100.0), "{stats}");

        s.qs_call("controlcentre", "close", &[]);
        wait_popup(&s, "");
        assert_eq!(control_centre(&s)["open"], false);
        let log = qs.log();
        let problems = quickshell::log_problems(&log);
        assert!(problems.is_empty(), "{problems:#?}");
        Ok(())
    }
}

/// Opens the power menu from the control centre's power button; waits until it has the keyboard
/// with Lock chosen.
fn open_power_menu(s: &Session, qs: &Client) -> Layer {
    let offset = open_control_centre(s, qs);
    click_in_control_centre(s, offset, "power");
    let layer = s
        .ipc()
        .wait_for_layer(|layer| layer.namespace == "quickshell-power" && layer.focused, PATIENCE);
    wait_until("the power menu", PATIENCE, || {
        let cc = control_centre(s);
        (cc["power"] == true && cc["powerSelected"] == "lock").then_some(())
    });
    assert_eq!(s.qs_state()["popup"], "power", "the control centre closes for it");
    s.wait_idle();
    layer
}

/// Moves the power menu's choice right to `verb`, one key at a time, checking each move (a key
/// Qt lost is pressed again).
fn choose(s: &Session, verb: &str) {
    for _ in 0..10 {
        let current = control_centre(s)["powerSelected"].clone();
        if current == verb {
            return;
        }
        s.ctl().tap("Right");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline && control_centre(s)["powerSelected"] == current {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    panic!("the power menu never chose {verb}");
}

/// The dry-run file's lines.
fn dry_run(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

scenario! {
    /// QS-17: the power button opens a layer covering the focused output, which Esc closes;
    /// with `QS_SKARN_POWER_DRYRUN`, Suspend writes `suspend` at once, Reboot writes `reboot`
    /// only at the second press, and Log out pressed twice ends Skarn cleanly.
    fn qs_17_power_menu() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;
        let file = s.dirs().path().join("power-dryrun");
        let qs = restart_qs(&s, &[("QS_SKARN_POWER_DRYRUN", file.to_str().unwrap())], |_| {});

        // It covers the focused output and Esc closes it.
        let layer = open_power_menu(&s, &qs);
        let output = s
            .ipc()
            .outputs()
            .into_iter()
            .find(|o| Some(&o.name) == layer.output.as_ref())
            .expect("the power menu is on no output");
        assert_eq!(focused_output(&s), output.name.as_str());
        assert_eq!(layer.geometry, output.logical, "{layer:?}");
        assert_eq!(layer.layer, "overlay", "{layer:?}");
        s.ctl().tap("Escape");
        wait_layer_gone(&s, "quickshell-power");
        assert_eq!(control_centre(&s)["power"], false);

        // Suspend acts at the first press.
        open_power_menu(&s, &qs);
        choose(&s, "suspend");
        s.ctl().tap("Return");
        wait_until("suspend in the dry-run file", PATIENCE, || (dry_run(&file) == "suspend\n").then_some(()));
        wait_layer_gone(&s, "quickshell-power");

        // Reboot asks for a second press.
        open_power_menu(&s, &qs);
        choose(&s, "reboot");
        s.ctl().tap("Return");
        wait_until("reboot armed", PATIENCE, || (control_centre(&s)["powerArmed"] == "reboot").then_some(()));
        assert_eq!(dry_run(&file), "suspend\n", "one press wrote something");
        s.ctl().tap("Return");
        wait_until("reboot in the dry-run file", PATIENCE, || {
            (dry_run(&file) == "suspend\nreboot\n").then_some(())
        });
        wait_layer_gone(&s, "quickshell-power");

        // Log out twice: Skarn's IPC exit, and Skarn ends with success.
        open_power_menu(&s, &qs);
        choose(&s, "logout");
        s.ctl().tap("Return");
        wait_until("log out armed", PATIENCE, || (control_centre(&s)["powerArmed"] == "logout").then_some(()));
        assert!(s.wait_skarn_exit(std::time::Duration::from_millis(500)).is_none(), "one press logged out");
        s.ctl().tap("Return");
        let status = s.wait_skarn_exit(PATIENCE).expect("Skarn did not exit");
        assert!(status.success(), "Skarn exited with {status}");
        assert_eq!(dry_run(&file), "suspend\nreboot\n");
        Ok(())
    }
}

/*
 * QS-18: the launcher (S1.QS.8, 04 §2.22)
 */

/// The fixture desktop entries: (id, name, `Categories=`). Between them they name four main
/// categories, one twice (AudioVideo and Video), and one app names none.
const LAUNCHER_APPS: &[(&str, &str, &str)] = &[
    ("skarn-e2e-editor", "E2E Editor", "Development;Utility;TextEditor;"),
    ("skarn-e2e-player", "E2E Player", "AudioVideo;Video;Player;"),
    ("skarn-e2e-game", "E2E Game", "Game;ArcadeGame;"),
    ("skarn-e2e-misc", "E2E Miscellany", ""),
];

/// The pane's categories those entries give, in the launcher's fixed order.
const LAUNCHER_CATEGORIES: &[&str] = &["Audio & Video", "Development", "Games", "Utilities", "Other"];

/// `qs` started by the launcher scenario itself, for the environment the session's own `qs` does
/// not get: only the fixture apps (`XDG_DATA_DIRS` names an empty directory, so the machine's
/// apps stay out) and the web-search seam.
struct LauncherShell<'a> {
    session: &'a Session,
    qs: Option<Client>,
    data_dirs: String,
    open_url: String,
}

impl LauncherShell<'_> {
    fn start(&mut self) {
        assert!(self.qs.is_none());
        let qs = self.session.spawn_with(
            &["qs", "-c", "skarn"],
            &[
                ("XDG_DATA_DIRS", &self.data_dirs),
                ("QS_SKARN_OPEN_URL", &self.open_url),
            ],
        );
        self.qs = Some(qs);
        let env = self.session.env().into_iter().collect();
        quickshell::wait_ready(&env).unwrap_or_else(|err| panic!("qs did not start: {err}\n{}", self.log()));
    }

    fn restart(&mut self) {
        if let Some(mut qs) = self.qs.take() {
            qs.terminate();
        }
        self.start();
    }

    fn log(&self) -> String {
        self.qs.as_ref().map(Client::log).unwrap_or_default()
    }

    fn call(&self, target: &str, function: &str, args: &[&str]) -> String {
        let env = self.session.env().into_iter().collect();
        quickshell::call(&env, target, function, args)
            .unwrap_or_else(|err| panic!("qs ipc call {target} {function}: {err}\n{}", self.log()))
    }

    /// The debug state's `launcher` object.
    fn state(&self) -> Value {
        let text = self.call("debug", "state", &[]);
        let state: Value =
            serde_json::from_str(&text).unwrap_or_else(|err| panic!("debug.state is not JSON ({err}): {text}"));
        state["launcher"].clone()
    }

    /// Waits until the launcher's state satisfies `check`.
    fn wait(&self, what: &str, check: impl Fn(&Value) -> bool) -> Value {
        wait_until(what, PATIENCE, || Some(self.state()).filter(|state| check(state)))
    }

    /// Opens the launcher with `text` typed in and waits for it to have the keyboard.
    fn query(&self, text: &str) {
        self.call("launcher", "query", &[text]);
        self.session.ipc().wait_for_layer(
            |layer| layer.namespace == "quickshell-launcher" && layer.focused,
            PATIENCE,
        );
        self.wait(&format!("the query {text:?}"), |state| state["query"] == text);
    }

    /// Presses `key` until the launcher's state satisfies `check`: a key that arrives before Qt
    /// has given the search field the focus is lost, and nothing tells the test when it has.
    fn press_until(&self, key: &str, what: &str, check: impl Fn(&Value) -> bool) {
        for _ in 0..5 {
            self.session.ctl().tap(key);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < deadline {
                if check(&self.state()) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
        panic!("{key} did not {what}\n{}", self.log());
    }

    fn press_until_closed(&self, key: &str) {
        self.press_until(key, "close the launcher", |state| state["open"] == false);
    }
}

/// Runs `argv` in the session to its end: whether it succeeded, and its output.
fn run_to_end(s: &Session, argv: &[&str]) -> (bool, String) {
    let mut client = s.spawn(argv);
    let status = client
        .wait_exit(PATIENCE)
        .unwrap_or_else(|| panic!("{} did not finish:\n{}", argv.join(" "), client.log()));
    (status.success(), client.log())
}

scenario! {
    /// QS-18: with fixture desktop entries in the private `XDG_DATA_HOME`, the launcher opens on
    /// the Favourites tab, a favourite added through `launcher favourite` survives a restart of
    /// `qs`, the categories are exactly the fixtures' main categories in the fixed order,
    /// `1 + 5` answers `6` and Enter puts it on the clipboard, `10 km to m` answers `10000 m`
    /// (qalc only), Esc clears a query before it closes, and Enter on a query that matches no
    /// app hands the web-search URL to `QS_SKARN_OPEN_URL`.
    fn qs18_launcher() -> Result<(), Skip> {
        gate()?;
        tools::require_tool("wl-paste")?;
        let s = SessionBuilder::new().quickshell().start()?;
        s.require_ipc()?;

        let applications = s.dirs().data.join("applications");
        std::fs::create_dir_all(&applications).unwrap();
        for (id, name, categories) in LAUNCHER_APPS {
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec=true\nIcon=application-x-executable\n\
                 Categories={categories}\n"
            );
            std::fs::write(applications.join(format!("{id}.desktop")), entry).unwrap();
        }
        let no_data = s.dirs().path().join("no-data");
        std::fs::create_dir_all(&no_data).unwrap();
        let open_url = s.dirs().path().join("open-url");
        s.stop_qs();
        let mut shell = LauncherShell {
            session: &s,
            qs: None,
            data_dirs: no_data.to_string_lossy().into_owned(),
            open_url: open_url.to_string_lossy().into_owned(),
        };
        shell.start();

        // The Favourites tab when it opens; the categories.
        shell.call("launcher", "toggle", &[]);
        let state = shell.wait("the launcher to open", |state| state["open"] == true);
        assert_eq!(state["pane"], "Favourites", "{state}");
        assert_eq!(state["categories"], json!(LAUNCHER_CATEGORIES), "{state}");
        assert_eq!(state["favourites"], json!([]), "{state}");
        shell.call("launcher", "toggle", &[]);
        shell.wait("the launcher to close", |state| state["open"] == false);

        // A favourite, kept across a restart.
        shell.call("launcher", "favourite", &["skarn-e2e-editor"]);
        shell.wait("the favourite", |state| state["favourites"] == json!(["skarn-e2e-editor"]));
        shell.restart();
        let state = shell.wait("the favourites after the restart", |state| {
            state["favourites"] == json!(["skarn-e2e-editor"])
        });
        assert_eq!(state["pane"], "Favourites", "{state}");
        assert_eq!(state["results"], json!(["skarn-e2e-editor"]), "{state}");

        // Arithmetic, copied by Enter.
        shell.query("1 + 5");
        shell.wait("the answer 6", |state| state["calc"] == "6");
        s.wait_idle();
        shell.press_until_closed("Return");
        wait_until("6 on the clipboard", PATIENCE, || {
            let (ok, text) = run_to_end(&s, &["wl-paste", "--no-newline"]);
            (ok && text == "6").then_some(())
        });

        // A conversion (qalc only: the fallback does plain arithmetic).
        if tools::which("qalc").is_some() {
            shell.query("10 km to m");
            let state = shell.wait("the answer 10000 m", |state| state["calc"] != Value::Null);
            assert_eq!(state["calc"], "10000 m", "{state}");
        } else {
            eprintln!("SKIP: qalc not installed (10 km to m)");
        }

        // Esc clears the query first, then closes.
        shell.query("E2E");
        let state = shell.wait("the search results", |state| state["results"].as_array().is_some_and(|r| r.len() == 4));
        assert_eq!(state["calc"], Value::Null, "{state}");
        s.wait_idle();
        shell.press_until("Escape", "clear the query", |state| state["query"] == "" && state["open"] == true);
        shell.press_until_closed("Escape");

        // A query no app matches: Enter searches the web.
        let query = "zzqx nothing here";
        shell.query(query);
        let state = shell.wait("the web row", |state| state["web"] != Value::Null);
        assert_eq!(state["results"], json!([]), "{state}");
        let url = "https://duckduckgo.com/?q=zzqx%20nothing%20here";
        assert_eq!(state["web"], url, "{state}");
        s.wait_idle();
        shell.press_until_closed("Return");
        wait_until("the search URL", PATIENCE, || {
            let text = std::fs::read_to_string(&open_url).ok()?;
            (text == format!("{url}\n")).then_some(())
        });

        let problems: Vec<String> =
            quickshell::log_problems(&shell.log()).into_iter().map(str::to_owned).collect();
        assert!(problems.is_empty(), "{problems:#?}");
        assert_no_protocol_kills(&s);
        Ok(())
    }
}

/// [`assert_shell_alive`]'s protocol check, for a `qs` the session did not start.
fn assert_no_protocol_kills(s: &Session) {
    let log = s.log();
    let killed: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("killed by a protocol error"))
        .collect();
    assert!(killed.is_empty(), "{killed:#?}");
}
