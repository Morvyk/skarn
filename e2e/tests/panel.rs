//! Skarn's own panel, end to end (S2 contract A14, 04 §2.7): the real Skarn with the real
//! `skarn-panel-helper` and `skarn-auth` on private session and system buses, with the fakes of
//! logind and polkit, and the helpers' test seams. PN-0 (TEST.1) checks the harness itself; the
//! cross-cutting scenarios are TEST.6's and the component ones TEST.7's and TEST.8's, each
//! appended here.
//!
//! Every scenario begins with `gate()?` and `SessionBuilder::new().panel()`, finds the panel's
//! places by their anchors (`panel-layout`), never by pixel positions, and waits on state, never
//! on sleeps.

use skarn_e2e::*;

scenario! {
    /// PN-0: a panel session starts with both helpers running on the private buses, answers
    /// `panel-stats` and `panel-layout`, survives a restart of Skarn with new helpers, and stops
    /// with nothing of it left running: Skarn exits on SIGTERM, both helpers exit when their links
    /// close, and no other process of the session (by its `XDG_RUNTIME_DIR`) outlives it but the
    /// buses and PipeWire.
    fn pn_0_a_panel_session_starts_and_stops_cleanly() -> Result<(), Skip> {
        gate()?;
        let mut s = SessionBuilder::new().panel().pipewire().bus_services_dir().start()?;
        let stats = s.panel_stats();
        assert!(stats.enabled);
        assert_eq!(stats.helpers.panel.state, "running", "{stats:?}");
        assert_eq!(stats.helpers.auth.state, "running", "{stats:?}");
        let panel = s.helper_pid(HelperKind::Panel).expect("the panel helper has no pid");
        let auth = s.helper_pid(HelperKind::Auth).expect("skarn-auth has no pid");
        assert_ne!(panel, auth);
        let tree = s.process_tree();
        assert!(tree.contains(&panel) && tree.contains(&auth), "the helpers are Skarn's children: {tree:?}");

        // The helper runs on the session's buses, never the user's or the machine's.
        let env = session::environ(panel).expect("the panel helper's environment");
        let get = |name: &str| env.get(std::ffi::OsStr::new(name)).and_then(|value| value.to_str());
        assert_eq!(get("DBUS_SESSION_BUS_ADDRESS"), Some(s.bus_address()));
        assert_eq!(get("DBUS_SYSTEM_BUS_ADDRESS"), s.system_bus_address());
        assert_eq!(get("SKARN_PANEL_OFFLINE"), Some("1"));
        assert_eq!(get("TZ"), Some("UTC"));
        // skarn-auth's polkit agent reaches the fake authority on the private system bus.
        let agent = s.polkit().wait_agent();
        assert!(!agent.path.is_empty(), "{agent:?}");
        wait_until("skarn-auth's polkit agent to be registered", PATIENCE, || {
            let stats = s.panel_stats();
            (stats.helpers.auth.services.get("polkit-agent").map(String::as_str) == Some("registered")).then_some(())
        });

        // The bar answers on its output (whatever the components put on it).
        let output = s.outputs()[0].clone();
        let layout = s.panel_layout(&output);
        assert!(layout.bar.is_some(), "no bar on {output}: {layout:?}");
        let launcher = s.anchor(&output, "launcher");
        assert!(launcher.width > 0 && launcher.height > 0);
        // The wall clock's verb passes through.
        s.set_wall_clock(WallClockSet::system());

        // A restart starts new helpers in the same directories, on the same buses and PipeWire.
        let pipewire = s.pipewire().pid();
        s.restart_skarn();
        let (new_panel, new_auth) = (s.helper_pid(HelperKind::Panel), s.helper_pid(HelperKind::Auth));
        assert!(new_panel.is_some_and(|pid| pid != panel), "{new_panel:?}");
        assert!(new_auth.is_some_and(|pid| pid != auth), "{new_auth:?}");
        assert_eq!(s.pipewire().pid(), pipewire);
        assert!(s.bus_services_dir().is_some_and(|dir| dir.is_dir()));
        s.anchor(&output, "launcher");

        let status = s.stop_skarn();
        assert!(status.success(), "Skarn exited with {status}:\n{}", s.log_tail(40));
        let left = s.leftover_processes();
        assert!(left.is_empty(), "processes of the session outlived Skarn: {left:?}");
        let panics = s.logs_contain("panicked at");
        assert!(panics.is_empty(), "a process of the session panicked: {panics:?}");
        Ok(())
    }
}

// ---- TEST.8 ----------------------------------------------------------------------------------
//
// The lock, the idle timers, the power grid and polkit (04 §2.7, PN-22, PN-25…PN-32, PN-35…PN-37,
// PN-51). The helpers are local to the module and named for it, so the append merges cleanly with
// TEST.6's and TEST.7's.

mod test8 {
    use std::time::{Duration, Instant};

    use serde_json::json;
    use skarn_e2e::dirs::PANEL_PASSWORD;
    use skarn_e2e::*;
    use skarn_testkit::{HelperVerdict, Identity, Outcome};

    /// A password no product ever accepts, typed to see it is not kept anywhere (PN-25, PN-32).
    const SENTINEL: &str = "wrong-S2-sentinel";

    /// The session's only output.
    fn output(s: &Session) -> String {
        s.outputs()[0].clone()
    }

    /// The lock's phase on `output` as `panel-layout` reports it.
    fn phase(s: &Session, output: &str) -> String {
        s.panel_layout(output).lock.phase
    }

    /// Whether Skarn says the session is locked (S1's IPC `session`).
    fn ipc_locked(s: &Session) -> Option<bool> {
        s.ipc().request("session", json!({})).ok()?["session"]["locked"].as_bool()
    }

    /// Who holds the keyboard, from the IPC's `focus` (`window`, `dialog`, `lock`, …).
    fn keyboard(s: &Session) -> String {
        s.ipc().request("focus", Value::Null).expect("the focus query failed")["focus"]["keyboard"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// The outputs' power states as the IPC reports them.
    fn powers(s: &Session) -> Vec<String> {
        let reply = s.ipc().request("outputs", Value::Null).expect("the outputs query failed");
        reply["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["power"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// How many pixels of `rgb` (within a few steps) `output` shows.
    fn count_pixels(s: &Session, output: &str, rgb: Rgb) -> usize {
        s.readback(output, None).pixels().filter(|p| p.near(rgb, 8)).count()
    }

    /// Waits until `output` shows the native lock: the phase `locked`, `internal`, and the field.
    fn wait_locked(s: &Session, output: &str) {
        wait_until("the native lock", PATIENCE, || {
            let lock = s.panel_layout(output).lock;
            (lock.phase == "locked" && lock.internal).then_some(())
        });
        s.anchor(output, "lock:field");
    }

    /// The dot count the lock's field shows.
    fn dots(s: &Session, output: &str) -> Option<usize> {
        s.panel_layout(output).anchor("lock:field")?.label.as_deref()?.parse().ok()
    }

    /// The lines of the session's logs and records that contain `secret`, but for Skarn's debug
    /// echo of the test socket's own request (`type "…"`): that line is the test typing it, the
    /// input the product is checked against, not something the product kept (PN-32).
    fn leaks(s: &Session, secret: &str) -> Vec<String> {
        let mut lines = s.logs_contain(secret);
        lines.retain(|line| !line.contains("test socket: request"));
        lines
    }

    /// Types `text` and presses Return.
    fn submit(s: &Session, text: &str) {
        s.ctl().type_text(text);
        s.ctl().tap("Return");
    }

    scenario! {
        /// PN-25 and PN-32 (`panel_lock_unlock_with_pam`): `Super+L` locks with the native lock,
        /// which shows no window pixels; a wrong password leaves it locked with "Wrong password"
        /// (the field shows the dot count only, never the text); the test password unlocks and
        /// the window has the focus again. Neither password is left in any log, record or label.
        fn panel_lock_unlock_with_pam() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let _window = s.solid_window("secret", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "secret" && w.visible && w.focused);
            s.park_pointer();
            s.wait_idle();
            assert!(count_pixels(&s, &out, Rgb(255, 0, 0)) > 1000, "the window is not on screen");

            s.ctl().tap("Super+L");
            wait_locked(&s, &out);
            wait_until("the session to be locked", PATIENCE, || (ipc_locked(&s) == Some(true)).then_some(()));
            assert_eq!(keyboard(&s), "lock");
            s.wait_idle();
            let red = count_pixels(&s, &out, Rgb(255, 0, 0));
            assert_eq!(red, 0, "the window shows through the lock");

            s.ctl().type_text(SENTINEL);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(SENTINEL.len())).then_some(()));
            s.ctl().tap("Return");
            let error = wait_until("PAM's answer", PATIENCE, || {
                s.panel_layout(&out).anchor("lock:error").and_then(|anchor| anchor.label.clone())
            });
            assert_eq!(error, "Wrong password");
            assert_eq!(ipc_locked(&s), Some(true), "a wrong password unlocked the session");
            assert_eq!(phase(&s, &out), "locked");
            assert_eq!(dots(&s, &out), Some(0), "the field kept the wrong password");

            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));
            wait_until("the phase unlocked", PATIENCE, || (phase(&s, &out) == "unlocked").then_some(()));
            s.wait_window(|w| w.app_id == "secret" && w.focused);
            assert_eq!(keyboard(&s), "window");

            // PN-32 for this half: no secret in any log, record or label.
            for secret in [PANEL_PASSWORD, SENTINEL] {
                let found = leaks(&s, secret);
                assert!(found.is_empty(), "{secret:?} is in the session's logs: {found:?}");
            }
            let layout = format!("{:?}", s.panel_layout(&out));
            assert!(!layout.contains(PANEL_PASSWORD) && !layout.contains(SENTINEL), "{layout}");
            Ok(())
        }
    }

    scenario! {
        /// PN-26 (`panel_idle_locks_and_blanks`): with `[idle] lock_after = 2` and `screen_off_after
        /// = 4` the panel locks the session after about 2 s without input, hiding every window,
        /// and turns the outputs off after about 4 s; a key wakes them and the session stays
        /// locked (the S1 QS-9 shape). The timers run on Skarn's monotonic clock, which the harness
        /// cannot move, so the timeouts are short real ones.
        fn panel_idle_locks_and_blanks() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new()
                .config("[idle]\nlock_after = 2\nscreen_off_after = 4\n")
                .panel()
                .start()?;
            let out = output(&s);
            let _window = s.solid_window("secret", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "secret" && w.visible);
            s.park_pointer();
            let idle_since = Instant::now();

            wait_locked(&s, &out);
            let locked_after = idle_since.elapsed();
            assert!(locked_after >= Duration::from_millis(1500), "locked after {locked_after:?}");
            assert_eq!(ipc_locked(&s), Some(true));
            let red = count_pixels(&s, &out, Rgb(255, 0, 0));
            assert_eq!(red, 0, "the window shows through the lock");

            wait_until("the outputs to power off", PATIENCE, || {
                powers(&s).iter().all(|power| power == "off").then_some(())
            });
            let off_after = idle_since.elapsed();
            assert!(off_after >= Duration::from_millis(3500), "off after {off_after:?}");
            assert!(off_after > locked_after, "the outputs went off before the lock");

            s.ctl().tap("Shift_L");
            wait_until("a key to wake the outputs", PATIENCE, || {
                powers(&s).iter().all(|power| power == "on").then_some(())
            });
            assert_eq!(ipc_locked(&s), Some(true), "waking unlocked the session");
            assert_eq!(phase(&s, &out), "locked");
            Ok(())
        }
    }

    scenario! {
        /// PN-27: with `lock_after = 2` an IPC `inhibit-idle` holds the lock off (still unlocked
        /// after 4 s); released, the session locks within a few seconds.
        fn panel_idle_inhibit_holds_the_lock_off() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new()
                .config("[idle]\nlock_after = 2\nscreen_off_after = 0\n")
                .panel()
                .start()?;
            let out = output(&s);
            let holder = Ipc::connect(s.ipc().path()).expect("a second IPC connection");
            holder
                .action(json!({ "inhibit-idle": { "state": "on", "reason": "pn27" } }))
                .expect("inhibit-idle failed");
            s.park_pointer();
            let held_since = Instant::now();
            while held_since.elapsed() < Duration::from_secs(4) {
                assert_eq!(phase(&s, &out), "unlocked", "locked under an idle inhibitor");
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(ipc_locked(&s), Some(false));
            drop(holder);
            let released = Instant::now();
            wait_locked(&s, &out);
            let after = released.elapsed();
            assert!(after < Duration::from_secs(6), "locked {after:?} after the release");
            Ok(())
        }
    }

    /// A second, timestamped recorder of the IPC's events: the harness's own does not say when an
    /// event came, and PN-28 is about what came first.
    struct Timed {
        events: std::sync::Arc<std::sync::Mutex<Vec<(Instant, Value)>>>,
    }

    impl Timed {
        fn start(s: &Session) -> Timed {
            let client = skarn_ipc::Client::connect_with(s.ipc().path(), "skarn-e2e-timed", Some(PATIENCE))
                .expect("cannot connect the timed recorder");
            let mut stream = client.subscribe(None, true).expect("cannot subscribe the timed recorder");
            let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let shared = events.clone();
            std::thread::spawn(move || {
                while let Some(Ok(event)) = stream.next_value() {
                    shared.lock().unwrap().push((Instant::now(), event));
                }
            });
            Timed { events }
        }

        /// When the first event matching `pred` came, if it did.
        fn when(&self, pred: impl Fn(&Value) -> bool) -> Option<Instant> {
            self.events.lock().unwrap().iter().find(|(_, event)| pred(event)).map(|(at, _)| *at)
        }
    }

    /// The sleep delay inhibitors logind handed out, in order.
    fn sleep_inhibitors(s: &Session) -> Vec<skarn_testkit::Inhibitor> {
        s.logind()
            .inhibitors()
            .into_iter()
            .filter(|inhibitor| inhibitor.what.contains("sleep") && inhibitor.mode == "delay")
            .collect()
    }

    scenario! {
        /// PN-28: logind's `PrepareForSleep(true)` locks the session, and the sleep delay
        /// inhibitor is released only after the IPC's `session` event has reported the lock (the
        /// lock is on screen before the machine sleeps); `PrepareForSleep(false)` takes a new
        /// inhibitor; the locked hint is set.
        fn panel_sleep_locks_before_the_inhibitor_is_released() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            s.ipc().require_events()?;
            let out = output(&s);
            let held = wait_until("the sleep delay inhibitor", PATIENCE, || {
                sleep_inhibitors(&s).into_iter().next()
            });
            assert!(held.closed.is_none(), "{held:?}");
            let timed = Timed::start(&s);

            s.logind().emit_prepare_for_sleep(true);
            wait_locked(&s, &out);
            let closed = s.logind().wait_inhibitor_closed(0, PATIENCE);
            let closed_at = closed.closed.expect("a closed inhibitor has its time");
            let reported = wait_until("the session event reporting the lock", PATIENCE, || {
                timed.when(|event| event["event"] == "session-changed" && event["session"]["locked"] == true)
            });
            assert!(reported <= closed_at, "the inhibitor was released before the lock was reported");
            wait_until("the locked hint", PATIENCE, || s.logind().locked_hint().then_some(()));
            assert!(
                s.logs_contain("logind: SetLockedHint true").len() == 1,
                "{:?}",
                s.logind().calls()
            );

            s.logind().emit_prepare_for_sleep(false);
            wait_until("a new sleep inhibitor", PATIENCE, || {
                sleep_inhibitors(&s).iter().any(|inhibitor| inhibitor.closed.is_none()).then_some(())
            });
            assert_eq!(phase(&s, &out), "locked", "waking from sleep unlocked the session");
            Ok(())
        }
    }

    /// The uid polkit is asked to authenticate as: the session's user.
    fn own_identity() -> Identity {
        Identity::User(rustix::process::getuid().as_raw())
    }

    /// A request for `cookie` from the fake authority, to the session's user.
    fn ask(s: &Session, cookie: &str) -> skarn_testkit::BeginHandle {
        s.polkit()
            .begin("org.test.action", "Test wants to act", "", &[], cookie, &[own_identity()])
    }

    /// Waits until skarn-auth's polkit agent is registered with the fake authority.
    fn wait_agent(s: &Session) {
        s.polkit().wait_agent();
        wait_until("skarn-auth's polkit agent", PATIENCE, || {
            let stats = s.panel_stats();
            (stats.helpers.auth.services.get("polkit-agent").map(String::as_str) == Some("registered")).then_some(())
        });
    }

    /// Waits until Skarn's dialog holds the keyboard (S1's IPC `focus`), which the polkit dialog
    /// does while it is up: it has no `panel-layout` anchors (L50).
    fn wait_dialog(s: &Session) {
        wait_until("the polkit dialog", PATIENCE, || (keyboard(s) == "dialog").then_some(()));
    }

    /// Waits until no dialog holds the keyboard.
    fn wait_no_dialog(s: &Session) {
        wait_until("the polkit dialog to go", PATIENCE, || (keyboard(s) != "dialog").then_some(()));
    }

    scenario! {
        /// PN-29 (`panel_polkit_fake_authority`): a request from the fake authority opens the
        /// dialog (the modal that holds the keyboard, drawing over the window); the test password
        /// answers it (the fake helper's session `Correct`, the call returns, the dialog goes);
        /// a wrong password is `Wrong` and the dialog stays; Esc cancels the request.
        fn panel_polkit_fake_authority() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let _window = s.solid_window("app", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "app" && w.visible && w.focused);
            s.park_pointer();
            s.wait_idle();
            assert!(count_pixels(&s, &out, Rgb(255, 0, 0)) > 1000, "the window is not on screen");
            wait_agent(&s);

            let first = ask(&s, "cookie-1");
            wait_dialog(&s);
            s.wait_idle();
            let dimmed = count_pixels(&s, &out, Rgb(255, 0, 0));
            assert_eq!(dimmed, 0, "the dialog's scrim does not dim the window");
            submit(&s, PANEL_PASSWORD);
            let sessions = s.agent_helper().wait_sessions(1, PATIENCE);
            assert_eq!(sessions[0].verdict, HelperVerdict::Correct, "{sessions:?}");
            assert_eq!(sessions[0].cookie, "cookie-1");
            assert_eq!(first.wait(), Outcome::Ok);
            assert!(first.authorized());
            wait_no_dialog(&s);
            s.wait_window(|w| w.app_id == "app" && w.focused);
            assert_eq!(keyboard(&s), "window");

            let second = ask(&s, "cookie-2");
            wait_dialog(&s);
            submit(&s, SENTINEL);
            let sessions = s.agent_helper().wait_sessions(2, PATIENCE);
            assert_eq!(sessions[1].verdict, HelperVerdict::Wrong, "{sessions:?}");
            assert_eq!(sessions[1].cookie, "cookie-2");
            assert_eq!(second.outcome(), None, "a wrong password ended the request");
            assert_eq!(keyboard(&s), "dialog", "the dialog went after a wrong password");
            s.ctl().tap("Escape");
            assert_eq!(second.wait(), Outcome::Cancelled);
            wait_no_dialog(&s);
            assert!(!second.authorized());
            Ok(())
        }
    }

    scenario! {
        /// PN-30: a polkit request that comes while the native lock holds shows no dialog (the
        /// lock keeps the keyboard, and the dialog waits); after the unlock it appears and the
        /// test password answers it.
        fn panel_polkit_request_waits_for_the_unlock() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            wait_agent(&s);
            s.ctl().tap("Super+L");
            wait_locked(&s, &out);

            let request = ask(&s, "cookie-locked");
            s.polkit().wait_call("BeginAuthentication org.test.action cookie-locked");
            // Nothing shows for as long as the lock holds: the keyboard stays the lock's.
            let until = Instant::now() + Duration::from_secs(2);
            while Instant::now() < until {
                assert_eq!(keyboard(&s), "lock", "a dialog came up over the lock");
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(request.outcome(), None);
            assert!(s.agent_helper().sessions().is_empty());

            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));
            wait_dialog(&s);
            submit(&s, PANEL_PASSWORD);
            assert_eq!(request.wait(), Outcome::Ok);
            assert!(request.authorized());
            wait_no_dialog(&s);
            Ok(())
        }
    }

    scenario! {
        /// PN-31: with the fake authority refusing a second agent, skarn-auth's agent is `taken`
        /// after a restart; a request then reaches nobody, so no dialog opens. (The control
        /// centre's "Handled by another program" line for polkit is not drawn: L50 lists it as
        /// not done, and `World::handled_elsewhere` is what a component would ask.)
        fn panel_polkit_taken_shows_no_dialog() -> Result<(), Skip> {
            gate()?;
            let mut s = SessionBuilder::new().panel().start()?;
            wait_agent(&s);
            s.polkit().reject_registration(true);
            s.restart_skarn();
            let state = wait_until("the agent to be taken", PATIENCE, || {
                let stats = s.panel_stats();
                let state = stats.helpers.auth.services.get("polkit-agent")?.clone();
                (state != "starting" && state != "ready").then_some(state)
            });
            assert!(state.starts_with("taken"), "{state:?}");
            assert!(s.polkit().agents().is_empty(), "{:?}", s.polkit().agents());
            let rejected = s.logs_contain("RegisterAuthenticationAgent");
            assert!(!rejected.is_empty(), "the agent never tried to register: {:?}", s.polkit().calls());
            std::thread::sleep(Duration::from_millis(500));
            assert_ne!(keyboard(&s), "dialog");
            Ok(())
        }
    }

    /// Opens the power grid on `output` with `panel-toggle` and waits for its tiles.
    fn open_power_grid(s: &Session, output: &str) {
        s.ipc()
            .action(json!({ "panel-toggle": { "popup": "power", "output": output } }))
            .expect("panel-toggle power failed");
        s.anchor(output, "power:shut-down");
    }

    /// The logind calls that are power actions (`Suspend`, `Reboot`, `PowerOff`, `Hibernate`).
    fn power_calls(s: &Session) -> Vec<String> {
        s.logind()
            .calls()
            .into_iter()
            .filter(|call| ["Suspend", "Hibernate", "Reboot", "PowerOff"].iter().any(|name| call.starts_with(name)))
            .collect()
    }

    scenario! {
        /// PN-22 (`panel_power_grid_reboot_needs_two_presses`): the control centre's power button
        /// opens the grid; `Sleep` locks the session first and then records `Suspend(false)` on the
        /// fake logind; one `Shut down` press records nothing and arms the tile, the second within
        /// 3 s records `PowerOff(false)`; an armed `Reboot` lapses after 3 s; `Log out` twice ends
        /// Skarn with status 0. Everything goes to the fake logind on the private system bus.
        fn panel_power_grid_reboot_needs_two_presses() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let _window = s.solid_window("app", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "app" && w.visible && w.focused);

            s.click_anchor(&out, "control-centre");
            s.click_anchor(&out, "control-centre:power");
            for tile in ["power-grid", "power:lock", "power:log-out", "power:sleep", "power:reboot"] {
                s.anchor(&out, tile);
            }
            s.anchor(&out, "power:shut-down");

            // Sleep: locked first, then logind is asked (with interactive = false).
            s.click_anchor(&out, "power:sleep");
            wait_locked(&s, &out);
            let call = s.logind().wait_call("Suspend");
            assert_eq!(call, "Suspend false");
            assert_eq!(ipc_locked(&s), Some(true), "Suspend came without the lock");
            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));
            assert_eq!(power_calls(&s), ["Suspend false"]);

            // Shut down: the first press only arms the tile.
            open_power_grid(&s, &out);
            s.click_anchor(&out, "power:shut-down");
            let armed = wait_until("the armed line", PATIENCE, || {
                s.panel_layout(&out).anchor("power-grid:armed").and_then(|anchor| anchor.label.clone())
            });
            assert!(!armed.is_empty());
            assert_eq!(power_calls(&s), ["Suspend false"], "one press acted");
            s.click_anchor(&out, "power:shut-down");
            assert_eq!(s.logind().wait_call("PowerOff"), "PowerOff false");
            assert_eq!(power_calls(&s), ["Suspend false", "PowerOff false"]);
            wait_until("the grid to close", PATIENCE, || {
                s.panel_layout(&out).anchor("power-grid").is_none().then_some(())
            });

            // An armed press lapses: the next one, after three seconds, only arms again.
            open_power_grid(&s, &out);
            s.click_anchor(&out, "power:reboot");
            s.anchor(&out, "power-grid:armed");
            wait_until("the arming to lapse", Duration::from_secs(6), || {
                s.panel_layout(&out).anchor("power-grid:armed").is_none().then_some(())
            });
            s.click_anchor(&out, "power:reboot");
            s.anchor(&out, "power-grid:armed");
            assert_eq!(power_calls(&s), ["Suspend false", "PowerOff false"], "a lapsed press acted");
            s.click_anchor(&out, "power:reboot");
            assert_eq!(s.logind().wait_call("Reboot"), "Reboot false");
            wait_until("the grid to close", PATIENCE, || {
                s.panel_layout(&out).anchor("power-grid").is_none().then_some(())
            });

            // Log out twice: Skarn exits with status 0 (the session ends).
            open_power_grid(&s, &out);
            s.click_anchor(&out, "power:log-out");
            s.anchor(&out, "power-grid:armed");
            assert!(s.wait_skarn_exit(Duration::from_millis(300)).is_none(), "one press logged out");
            s.click_anchor(&out, "power:log-out");
            let status = s.wait_skarn_exit(PATIENCE).expect("Skarn did not exit after two Log out presses");
            assert!(status.success(), "Skarn exited with {status}:\n{}", s.log_tail(20));
            assert_eq!(power_calls(&s), ["Suspend false", "PowerOff false", "Reboot false"]);
            Ok(())
        }
    }

    /// skarn-auth's PAM state in `panel-stats`.
    fn pam_state(s: &Session) -> Option<String> {
        s.panel_stats().helpers.auth.services.get("pam").cloned()
    }

    /// Whether the notification history shows a card with `summary`: opens the notifications
    /// popup on `output` for a look, and closes it again.
    fn history_has(s: &Session, output: &str, summary: &str) -> bool {
        let open = |on: bool| {
            let shown = s.panel_layout(output).anchor("notifications").is_some();
            if shown != on {
                s.ipc()
                    .action(json!({ "panel-toggle": { "popup": "notifications", "output": output } }))
                    .expect("panel-toggle notifications failed");
            }
        };
        open(true);
        s.anchor(output, "notifications");
        let found = s.panel_layout(output).anchors.iter().any(|anchor| {
            anchor.key.starts_with("notification:")
                && anchor.label.as_deref() == Some(summary)
                && !anchor.key[13..].contains(':')
        });
        open(false);
        found
    }

    /// Asserts that locking is refused in this session (D7): `Super+L` and the `lock` action do
    /// not lock, and the history says "Locking is unavailable".
    fn assert_locking_refused(s: &Session, output: &str) {
        s.ctl().tap("Super+L");
        wait_until("the notification", PATIENCE, || history_has(s, output, "Locking is unavailable").then_some(()));
        assert_eq!(phase(s, output), "unlocked");
        assert_eq!(ipc_locked(s), Some(false));
        let reply = s.ipc().action(json!({ "lock": {} }));
        assert!(reply.is_err(), "the lock action was accepted: {reply:?}");
        assert_eq!(ipc_locked(s), Some(false));
    }

    scenario! {
        /// PN-35: while the native lock holds, `kill -9` of skarn-auth leaves the session locked; it
        /// is restarted, and afterwards the test password unlocks.
        fn panel_lock_survives_the_auth_helper_dying() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            s.ctl().tap("Super+L");
            wait_locked(&s, &out);
            let auth = s.helper_pid(HelperKind::Auth).expect("skarn-auth has no pid");
            rustix::process::kill_process(
                rustix::process::Pid::from_raw(auth as i32).unwrap(),
                rustix::process::Signal::KILL,
            )
            .expect("cannot kill skarn-auth");

            // Locked all the while it is gone and until it is back.
            wait_until("skarn-auth to run again", PATIENCE, || {
                assert_eq!(ipc_locked(&s), Some(true), "the session unlocked while skarn-auth was gone");
                assert_eq!(phase(&s, &out), "locked");
                let stats = s.panel_stats();
                let helper = &stats.helpers.auth;
                (helper.state == "running" && helper.pid != Some(auth) && helper.restarts >= 1
                    && helper.services.get("pam").map(String::as_str) == Some("ready"))
                .then_some(())
            });
            assert_ne!(s.helper_pid(HelperKind::Auth), Some(auth));
            assert_eq!(keyboard(&s), "lock");

            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));
            Ok(())
        }
    }

    scenario! {
        /// PN-36: with `SKARN_AUTH_HELPER` naming nothing, skarn-auth is `missing`; `Super+L` does
        /// not lock (D7) and the history says "Locking is unavailable"; nor does `lock_after`
        /// lock the session, not even after twice its time.
        fn panel_missing_auth_helper_refuses_to_lock() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new()
                .config("[idle]\nlock_after = 2\n")
                .skarn_env("SKARN_AUTH_HELPER", "/nonexistent/skarn-auth")
                .skarn_alone()
                .portal()
                .without_helper_wait()
                .panel()
                .start()?;
            let out = output(&s);
            wait_until("skarn-auth to be missing", PATIENCE, || {
                (s.panel_stats().helpers.auth.state == "missing").then_some(())
            });
            wait_until("the panel helper", PATIENCE, || {
                (s.panel_stats().helpers.panel.state == "running").then_some(())
            });
            s.anchor(&out, "launcher");
            let quiet = Instant::now();
            assert_locking_refused(&s, &out);
            // The idle lock is refused too: nothing counts as input from here on.
            s.park_pointer();
            let idle_since = Instant::now();
            while idle_since.elapsed() < Duration::from_secs(4) {
                assert_eq!(phase(&s, &out), "unlocked", "the idle lock locked without skarn-auth");
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(quiet.elapsed() >= Duration::from_secs(4));
            assert_eq!(ipc_locked(&s), Some(false));
            Ok(())
        }
    }

    scenario! {
        /// PN-37: a `[lock] pam_config_dir` without a `skarn-lock` file leaves PAM unavailable
        /// (`unavailable:not-installed`) after a reload, and locking is refused as in PN-36.
        fn panel_missing_pam_service_refuses_to_lock() -> Result<(), Skip> {
            gate()?;
            // The portal carries Skarn's own notifications to the panel's daemon.
            let s = SessionBuilder::new().portal().panel().start()?;
            let out = output(&s);
            assert_eq!(pam_state(&s).as_deref(), Some("ready"));

            let empty = s.dirs().path().join("pam-empty");
            std::fs::create_dir(&empty).expect("cannot make the empty PAM directory");
            let config = std::fs::read_to_string(s.config_path()).expect("cannot read the config");
            let mut replaced = false;
            let config: Vec<String> = config
                .lines()
                .map(|line| {
                    if line.trim_start().starts_with("pam_config_dir") {
                        replaced = true;
                        format!("pam_config_dir = \"{}\"", empty.display())
                    } else {
                        line.to_owned()
                    }
                })
                .collect();
            assert!(replaced, "the session's config has no pam_config_dir line");
            std::fs::write(s.config_path(), config.join("\n") + "\n").expect("cannot write the config");
            s.ipc().action(json!("reload-config")).expect("reload-config failed");

            let state = wait_until("PAM to be unavailable", PATIENCE, || {
                pam_state(&s).filter(|state| state.starts_with("unavailable"))
            });
            assert_eq!(state, "unavailable:not-installed");
            assert_locking_refused(&s, &out);
            Ok(())
        }
    }

    scenario! {
        /// PN-51 (02's K-6, L3): while the native lock shows, an `ext-image-copy-capture` of the
        /// output (the e2e capture probe) is the lock colour only, though the screen itself shows
        /// the lock screen (its field, clock and dots); after the unlock the capture shows the
        /// window again.
        fn panel_capture_of_a_locked_output_is_the_lock_colour() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().config("[lock]\ncolor = \"#204080\"\n").panel().start()?;
            let out = output(&s);
            let colour = Rgb(0x20, 0x40, 0x80);
            let _window = s.solid_window("app", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "app" && w.visible && w.focused);
            s.park_pointer();
            s.wait_idle();

            s.ipc().action(json!({ "lock": {} })).expect("the lock action failed");
            wait_locked(&s, &out);
            s.wait_idle();
            let field = s.anchor(&out, "lock:field");
            let shown = s.readback(&out, None);
            assert!(!shown.all_near(colour, 2), "the screen shows no lock screen: {}", shown.describe());

            let path = s.dirs().path().join("pn51-locked.png");
            let captured = probes::capture_output(&s, &out, &path);
            let off = captured.fraction(|p| !p.near(colour, 0));
            assert!(off == 0.0, "{:.4} of the capture is not the lock colour: {}", off, captured.describe());
            // The field's own rectangle in particular (the pointer is not captured).
            let inside = captured.crop(field.x as u32, field.y as u32, field.width as u32, field.height as u32);
            assert!(inside.all_near(colour, 0), "the field shows in the capture");

            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            let typed = probes::capture_output(&s, &out, &s.dirs().path().join("pn51-typed.png"));
            assert!(typed.all_near(colour, 0), "the dots show in the capture");
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));
            s.park_pointer();
            s.wait_idle();
            let after = probes::capture_output(&s, &out, &s.dirs().path().join("pn51-unlocked.png"));
            assert!(after.fraction(|p| p.near(Rgb(255, 0, 0), 8)) > 0.03, "{}", after.describe());
            Ok(())
        }
    }

    /// Every process of the session that has a readable `/proc/<pid>/{cmdline,environ,comm}`,
    /// checked for `secret` (PN-32). Returns what could not be read too, by pid and file.
    fn proc_leaks(pids: &[u32], secrets: &[&str]) -> (Vec<String>, Vec<String>) {
        let (mut found, mut unreadable) = (Vec::new(), Vec::new());
        for &pid in pids {
            for file in ["cmdline", "environ", "comm", "status", "limits"] {
                match std::fs::read(format!("/proc/{pid}/{file}")) {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        for secret in secrets {
                            if text.contains(secret) {
                                found.push(format!("/proc/{pid}/{file} holds {secret:?}"));
                            }
                        }
                    }
                    Err(_) => unreadable.push(format!("/proc/{pid}/{file}")),
                }
            }
        }
        (found, unreadable)
    }

    /// Files under `dir` (recursively) that are core dumps by their names, or hold a secret.
    fn files_with(dir: &std::path::Path, secrets: &[&str], hits: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                files_with(&path, secrets, hits);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == "core" || name.starts_with("core.") || name.ends_with(".core") {
                hits.push(format!("{}: a core file", path.display()));
            }
            // Only the text the session wrote (its logs, records and config), never the PNGs.
            // The PAM stack's check script is the definition of the right password.
            if kind.is_file() && !name.ends_with(".png") && !name.ends_with(".sock") && name != "check-password" {
                if let Ok(bytes) = std::fs::read(&path) {
                    if bytes.len() < 16 << 20 {
                        let text = String::from_utf8_lossy(&bytes);
                        for secret in secrets {
                            let kept = text
                                .lines()
                                .any(|line| line.contains(secret) && !line.contains("test socket: request"));
                            if kept {
                                hits.push(format!("{} holds {secret:?}", path.display()));
                            }
                        }
                    }
                }
            }
        }
    }

    scenario! {
        /// PN-32: after a lock with a wrong and a right password (PN-25) and a polkit request
        /// with a wrong and a right one (PN-29) in one session, neither password is anywhere: not
        /// in Skarn's log with its helpers' stderr, the fakes' records, `panel-layout`'s labels,
        /// `opened-urls`, any file of the session's directory, any readable `/proc` entry of the
        /// session's processes (skarn-auth is undumpable, so its environment is not one), and no
        /// core file exists; skarn-auth's core limit is 0. Skarn's debug echo of the test socket's
        /// own `type` request is the test typing, not something the product kept.
        fn panel_no_secret_anywhere() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().panel().start()?;
            let out = output(&s);
            let secrets = [PANEL_PASSWORD, SENTINEL];
            let mut labels = Vec::new();
            let mut look = |s: &Session| labels.push(format!("{:?}", s.panel_layout(&out)));
            wait_agent(&s);

            // The lock: a wrong password, then the right one.
            s.ctl().tap("Super+L");
            wait_locked(&s, &out);
            s.ctl().type_text(SENTINEL);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(SENTINEL.len())).then_some(()));
            look(&s);
            s.ctl().tap("Return");
            wait_until("PAM's answer", PATIENCE, || s.panel_layout(&out).anchor("lock:error").map(|_| ()));
            look(&s);
            s.ctl().type_text(PANEL_PASSWORD);
            wait_until("the dots", PATIENCE, || (dots(&s, &out) == Some(PANEL_PASSWORD.len())).then_some(()));
            look(&s);
            s.ctl().tap("Return");
            wait_until("the unlock", PATIENCE, || (ipc_locked(&s) == Some(false)).then_some(()));

            // The polkit dialog: a wrong password, then the right one (the request goes on).
            let request = ask(&s, "cookie-32");
            wait_dialog(&s);
            submit(&s, SENTINEL);
            s.agent_helper().wait_sessions(1, PATIENCE);
            assert_eq!(keyboard(&s), "dialog");
            // The conversation starts again, with a new prompt; typing waits for it to come.
            let mut answered = 1;
            wait_until("the dialog to take the right password", PATIENCE, || {
                submit(&s, PANEL_PASSWORD);
                let now = s.agent_helper().sessions().len();
                let moved = now > answered;
                answered = now;
                moved.then_some(())
            });
            assert_eq!(request.wait(), Outcome::Ok);
            wait_no_dialog(&s);
            look(&s);

            for secret in secrets {
                let found = leaks(&s, secret);
                assert!(found.is_empty(), "{secret:?} is in the session's logs or records: {found:?}");
                let opened = std::fs::read_to_string(&s.panel().dirs.opened_urls).unwrap_or_default();
                assert!(!opened.contains(secret), "{secret:?} is in opened-urls");
                assert!(labels.iter().all(|label| !label.contains(secret)), "{secret:?} is in a label");
            }
            let mut hits = Vec::new();
            files_with(s.dirs().path(), &secrets, &mut hits);
            assert!(hits.is_empty(), "{hits:?}");

            let tree = s.process_tree();
            let (found, unreadable) = proc_leaks(&tree, &secrets);
            assert!(found.is_empty(), "{found:?}");
            // skarn-auth made itself undumpable: its environment is not readable, and it writes no
            // core file (RLIMIT_CORE 0).
            let auth = s.helper_pid(HelperKind::Auth).expect("skarn-auth has no pid");
            assert!(
                unreadable.contains(&format!("/proc/{auth}/environ")),
                "skarn-auth's environment is readable: it is dumpable"
            );
            let limits = std::fs::read_to_string(format!("/proc/{auth}/limits")).expect("skarn-auth's limits");
            let core = limits.lines().find(|line| line.starts_with("Max core file size")).expect("a core limit");
            assert!(core.split_whitespace().rev().take(3).next() == Some("bytes") && core.contains(" 0 "), "{core}");
            Ok(())
        }
    }
}
