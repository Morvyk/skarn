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
