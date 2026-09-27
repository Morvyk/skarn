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
