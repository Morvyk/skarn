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

// ---- TEST.6 ----
//
// The cross-cutting scenarios (contract A14, 04 §2.7): rendering and configuration, performance,
// crash and restart of the helpers, names, the startup gate and coexistence with the port. Its
// own module, with its own helpers, so that TEST.7's and TEST.8's blocks below it merge as
// appends.

mod test6 {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use serde_json::json;
    use skarn_e2e::testctl::{Anchor, PanelLayout};
    use skarn_e2e::*;

    /// The wall clock of most scenarios: 2026-09-27T14:05:10Z.
    const CLOCK_1405: i64 = 1_790_517_910_000;

    /// The colours the rendering scenarios set, so that they know what they blend: a translucent
    /// blue bar with a faint white edge over a dark desktop, and a white label.
    const COLOURS: &str = r##"
[decorations]
panel_background = "#3060a0c0"
panel_border = "#ffffff40"
panel_desktop = "#182430"
panel_text = "#ffffff"

[panel.wallpaper]
enable = false
"##;

    /// The bar's colour and alpha, and the border's, as `COLOURS` sets them.
    const BAR: (Rgb, u8) = (Rgb(0x30, 0x60, 0xa0), 0xc0);
    const BORDER: (Rgb, u8) = (Rgb(0xff, 0xff, 0xff), 0x40);
    /// What Skarn clears an output to (`CLEAR_COLOR`, 0.10 0.10 0.12 in the target's encoding): the
    /// desktop under the bar when no wallpaper is drawn. `panel_desktop` is only what the
    /// wallpaper band shows behind a picture (the design's PN-1 blended over it: contract
    /// deviation, reported).
    const DESKTOP: Rgb = Rgb(26, 26, 31);

    const OUT: &str = "HEADLESS-1";

    /// The names the panel helper owns on the session bus.
    const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
    const WATCHER: &str = "org.kde.StatusNotifierWatcher";

    /// `over` at `alpha` blended over `under` in the encoding, as K-1 does.
    fn blend(over: Rgb, alpha: u8, under: Rgb) -> Rgb {
        let a = f64::from(alpha) / 255.0;
        let mix = |o: u8, u: u8| (f64::from(o) * a + f64::from(u) * (1.0 - a)).round() as u8;
        Rgb(mix(over.0, under.0), mix(over.1, under.1), mix(over.2, under.2))
    }

    /// A colour key of the effective config (`config-get`), `#rrggbb[aa]`, as (colour, alpha).
    fn config_colour(s: &Session, key: &str) -> (Rgb, u8) {
        let reply = s
            .ipc()
            .request("config-get", json!({ "key": key }))
            .unwrap_or_else(|err| panic!("config-get {key}: {err:?}"));
        let text = reply["value"]
            .as_str()
            .unwrap_or_else(|| panic!("{key} is not a string: {reply}"));
        let hex = text.trim_start_matches('#');
        let byte = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).unwrap_or_else(|_| panic!("bad colour {text}"));
        let alpha = if hex.len() == 8 { byte(6) } else { 0xff };
        (Rgb(byte(0), byte(2), byte(4)), alpha)
    }

    /// The output as the IPC reports it.
    fn output(s: &Session, name: &str) -> Output {
        s.ipc()
            .outputs()
            .into_iter()
            .find(|output| output.name.as_str() == name)
            .unwrap_or_else(|| panic!("the session has no output {name}"))
    }

    /// Rewrites the session's config file with `edit` applied to it (a plain write, which the
    /// watcher reloads as it would a saving editor's).
    fn edit_config(s: &Session, edit: impl FnOnce(&mut toml::Table)) {
        let path = s.config_path();
        let text = std::fs::read_to_string(path).expect("the session's config");
        let mut config: toml::Table = toml::from_str(&text).expect("the session's config is TOML");
        edit(&mut config);
        std::fs::write(path, toml::to_string(&config).expect("the config serialises"))
            .expect("cannot write the config");
    }

    /// Switches `[general] panel` by rewriting the file.
    fn set_panel(s: &Session, on: bool) {
        edit_config(s, |config| {
            config["general"]
                .as_table_mut()
                .unwrap()
                .insert("panel".into(), on.into());
        });
    }

    /// Waits until `name` has `reserved` logical rows less work area than output.
    fn wait_reserved(s: &Session, name: &str, reserved: i32) {
        wait_until(&format!("{name}'s work area to lose {reserved} rows"), PATIENCE, || {
            let output = output(s, name);
            (output.logical.height - output.work_area.height == reserved).then_some(())
        });
    }

    /// The layout of `name` once it shows a bar, and the bar.
    fn wait_bar(s: &Session, name: &str) -> (PanelLayout, LogicalRect) {
        wait_until(&format!("the bar on {name}"), PATIENCE, || {
            // With the panel off (or not yet on) the verb answers `no-panel`.
            let layout = s.ctl().request("panel-layout", json!({ "output": name })).ok()?;
            let layout: PanelLayout = serde_json::from_value(layout).ok()?;
            let bar = layout.bar?;
            Some((layout, bar))
        })
    }

    /// Whether `panel-layout` answers `no-panel`.
    fn no_panel(s: &Session, name: &str) -> bool {
        s.ctl()
            .request("panel-layout", json!({ "output": name }))
            .is_err_and(|err| err.code == "no-panel")
    }

    /// The label of `key` on `name`, if the anchor shows.
    fn label(s: &Session, name: &str, key: &str) -> Option<String> {
        s.panel_layout(name).anchor(key).and_then(|anchor| anchor.label.clone())
    }

    /// The owners of `names` on the session bus, by the probe (`bus-owners`), in order.
    fn owners(s: &Session, names: &[&str]) -> Vec<Option<u32>> {
        let out = s.dirs().path().join(format!("owners-{}.txt", names.join("-").len()));
        let mut args = vec!["bus-owners", "--out", out.to_str().unwrap()];
        args.extend_from_slice(names);
        let lines = probes::run(s, &args, PATIENCE);
        let owners = &lines.last().expect("bus-owners printed nothing")["owners"];
        names
            .iter()
            .map(|name| owners[*name].as_u64().map(|pid| pid as u32))
            .collect()
    }

    /// The command name of a process (`/proc/<pid>/comm`), if it runs.
    fn comm(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|text| text.trim().to_owned())
    }

    /// Whether the process `pid` is alive (and not a zombie waiting to be reaped).
    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| stat.rsplit(')').next().and_then(|rest| rest.trim().chars().next()))
            .is_some_and(|state| state != 'Z')
    }

    /// The rectangles of `layout`'s anchors, bar-local when `origin` is the bar's top.
    fn anchor_rects(layout: &PanelLayout, origin: i32) -> Vec<LogicalRect> {
        layout
            .anchors
            .iter()
            .map(|anchor| {
                LogicalRect::new(
                    anchor.rect.x,
                    anchor.rect.y - origin,
                    anchor.rect.width,
                    anchor.rect.height,
                )
            })
            .collect()
    }

    /// Whether the logical pixel (x, y) is inside any of `rects`.
    fn covered(rects: &[LogicalRect], x: i32, y: i32) -> bool {
        rects
            .iter()
            .any(|r| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
    }

    /// A one-output session, `width`×`height` at `scale`.
    fn one_output(width: i32, height: i32, scale: f64, config: &str) -> Result<Session, Skip> {
        let mut builder = SessionBuilder::new().no_outputs().output(OUT, width, height, 60);
        if scale != 1.0 {
            builder = builder.scale(OUT, scale);
        }
        builder.panel().config(config).start()
    }

    /// Checks a readback of the bar's strip (`scale` physical pixels a logical one) against the
    /// panel colours: outside `rects` (bar-local, logical) the border's row, then the panel
    /// colour over `desktop`, every pixel within 3. Pixels next to an anchor are not judged, and
    /// the dividers between the bar's groups (`divider`, which have no anchor) may show.
    fn check_strip(image: &Image, scale: f64, rects: &[LogicalRect], desktop: Rgb, divider: (Rgb, u8)) {
        let strip = blend(BAR.0, BAR.1, desktop);
        let edge = blend(BORDER.0, BORDER.1, strip);
        let line = blend(divider.0, divider.1, strip);
        let mut wrong = Vec::new();
        for y in 0..image.height {
            for x in 0..image.width {
                let (lx, ly) = (
                    (f64::from(x) / scale).floor() as i32,
                    (f64::from(y) / scale).floor() as i32,
                );
                let near = |dx: i32, dy: i32| covered(rects, lx + dx, ly + dy);
                if near(0, 0) || near(-1, 0) || near(1, 0) || near(0, -1) || near(0, 1) {
                    continue;
                }
                // The border is one logical pixel: the first row (at scale 1.5 the second is
                // half of it).
                let want = if y == 0 { edge } else { strip };
                let got = image.pixel(x, y);
                if !got.near(want, 3) && !got.near(line, 3) && !(scale > 1.0 && y == 1) {
                    wrong.push((x, y, got, want));
                }
            }
        }
        assert!(
            wrong.is_empty(),
            "{} pixels of the bar are not the panel colour over {desktop:?}, the first {:?}: {}",
            wrong.len(),
            &wrong[..wrong.len().min(6)],
            image.describe()
        );
    }

    scenario! {
        /// PN-1: 1280×720 at scale 1 with a maximised solid red window: the bar's bottom 46 rows
        /// are `panel_background` over `panel_desktop` outside the anchors (the first row the
        /// border's blend), `bar.rect = {0,674,1280,46}`, the window ends at y = 674 and the clock
        /// reads `14:05` in `panel_text`.
        fn pn_1_the_bar_is_drawn_under_a_maximised_window() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.visible);
            s.park_pointer();
            let (layout, bar) = wait_bar(&s, OUT);
            assert_eq!(bar, LogicalRect::new(0, 674, 1280, 46), "{layout:?}");
            assert_eq!(window.frame.y + window.frame.height, 674, "{window:?}");
            wait_until("the clock to read 14:05", PATIENCE, || {
                (label(&s, OUT, "clock").as_deref() == Some("14:05")).then_some(())
            });
            s.wait_idle();

            // The colours the scenario blends are the ones the config says.
            assert_eq!(config_colour(&s, "decorations.panel_background"), BAR);
            assert_eq!(config_colour(&s, "decorations.panel_border"), BORDER);

            let layout = s.panel_layout(OUT);
            let image = s.readback(OUT, Some(bar));
            assert_eq!((image.width, image.height), (1280, 46), "{}", image.describe());
            let divider = config_colour(&s, "decorations.panel_divider");
            check_strip(&image, 1.0, &anchor_rects(&layout, bar.y), DESKTOP, divider);

            // Above the bar the maximised window's red.
            let above = s.readback(OUT, Some(LogicalRect::new(400, 600, 200, 60)));
            assert!(above.all_near(Rgb(255, 0, 0), 2), "{}", above.describe());

            // The clock's label is drawn in `panel_text`.
            let clock = layout.anchor("clock").expect("the clock anchor").rect;
            let clock_image = s.readback(OUT, Some(clock));
            let share = clock_image.fraction(|p| p.near(Rgb(255, 255, 255), 48));
            assert!(share >= 0.02, "only {share:.4} of the clock's pixels are panel_text: {}", clock_image.describe());
            Ok(())
        }
    }

    scenario! {
        /// PN-2: 1920×1080 at scale 1.5: the bar is 69 physical rows (1011…1079) with no row of
        /// another colour up to the screen edge, the clock reads `14:05`, and the maximised window
        /// ends at physical row 1011.
        fn pn_2_the_bar_is_69_physical_rows_at_scale_one_and_a_half() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1920, 1080, 1.5, COLOURS)?;
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.visible);
            s.park_pointer();
            let (layout, bar) = wait_bar(&s, OUT);
            assert_eq!(bar, LogicalRect::new(0, 674, 1280, 46), "{layout:?}");
            // Physical row 1011 is where the window ends: logical 674 at 1.5.
            assert_eq!(window.frame.y + window.frame.height, 674, "{window:?}");
            wait_until("the clock to read 14:05", PATIENCE, || {
                (label(&s, OUT, "clock").as_deref() == Some("14:05")).then_some(())
            });
            s.wait_idle();

            let layout = s.panel_layout(OUT);
            let image = s.readback(OUT, Some(bar));
            assert_eq!((image.width, image.height), (1920, 69), "{}", image.describe());
            let divider = config_colour(&s, "decorations.panel_divider");
            check_strip(&image, 1.5, &anchor_rects(&layout, bar.y), DESKTOP, divider);

            // The row above the strip (physical 1010) is the window's, the strip starts at 1011.
            let rows = s.readback(OUT, Some(LogicalRect::new(400, 672, 200, 48)));
            assert_eq!(rows.height, 72, "{}", rows.describe());
            for y in 0..3 {
                assert!(rows.pixel(100, y).near(Rgb(255, 0, 0), 2), "row {} is not the window's: {}", 1008 + y, rows.describe());
            }
            assert!(!rows.pixel(100, 3).near(Rgb(255, 0, 0), 30), "row 1011 is not the bar's: {}", rows.describe());
            Ok(())
        }
    }

    scenario! {
        /// PN-3: with `panel = false` (the default) the session is S1's: no bar, `panel-layout`
        /// answers `no-panel`, no helper runs, nobody owns `org.freedesktop.Notifications`, and a
        /// maximised window fills the output.
        fn pn_3_without_the_panel_nothing_of_it_runs() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .config("[general]\npanel = false\n")
                .start()?;
            assert!(no_panel(&s, OUT), "panel-layout answered with the panel off");
            let stats = s.ctl().request("panel-stats", json!({}));
            assert!(stats.is_err_and(|err| err.code == "no-panel"));

            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.visible);
            let logical = output(&s, OUT).logical;
            assert_eq!(output(&s, OUT).work_area, logical, "the work area lost rows");
            assert_eq!(window.frame.y + window.frame.height, logical.height, "{window:?}");
            s.park_pointer();
            s.wait_idle();
            let strip = s.readback(OUT, Some(LogicalRect::new(0, 674, 1280, 46)));
            assert!(strip.all_near(Rgb(255, 0, 0), 2), "bar pixels with the panel off: {}", strip.describe());

            let names: Vec<String> = s.process_tree().into_iter().filter_map(comm).collect();
            assert!(
                !names.iter().any(|name| name.starts_with("skarn-panel") || name.starts_with("skarn-auth")),
                "a helper runs with the panel off: {names:?}"
            );
            assert_eq!(owners(&s, &[NOTIFICATIONS, WATCHER]), vec![None, None]);
            Ok(())
        }
    }

    scenario! {
        /// PN-4: the panel switched off and on again by rewriting the file: the helpers exit within
        /// 3 s and release their names, the strip goes and comes back, a maximised window resizes
        /// both times, and the second start's helpers are new processes.
        fn pn_4_the_panel_is_switched_off_and_on_live() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            wait_bar(&s, OUT);
            wait_reserved(&s, OUT, 46);
            let full = s.wait_window(|w| w.app_id == "red" && w.maximized && w.frame.height == 720 - 46);
            let (panel, auth) = (s.helper_pid(HelperKind::Panel).unwrap(), s.helper_pid(HelperKind::Auth).unwrap());
            assert_eq!(owners(&s, &[NOTIFICATIONS, WATCHER]), vec![Some(panel), Some(panel)]);

            set_panel(&s, false);
            let off = Instant::now();
            wait_until("the helpers to exit", Duration::from_secs(3), || {
                (!alive(panel) && !alive(auth)).then_some(())
            });
            eprintln!("the helpers exited {:?} after the file was written", off.elapsed());
            wait_until("the panel to go", PATIENCE, || no_panel(&s, OUT).then_some(()));
            wait_reserved(&s, OUT, 0);
            let grown = s.wait_window(|w| w.app_id == "red" && w.frame.height == 720);
            assert!(grown.maximized, "{grown:?} (was {full:?})");
            wait_until("the names to be released", PATIENCE, || {
                (owners(&s, &[NOTIFICATIONS, WATCHER]) == vec![None, None]).then_some(())
            });
            s.park_pointer();
            s.wait_idle();
            let strip = s.readback(OUT, Some(LogicalRect::new(0, 674, 1280, 46)));
            assert!(strip.all_near(Rgb(255, 0, 0), 2), "bar pixels with the panel off: {}", strip.describe());

            set_panel(&s, true);
            let (bar_layout, bar) = wait_bar(&s, OUT);
            assert_eq!(bar, LogicalRect::new(0, 674, 1280, 46), "{bar_layout:?}");
            wait_reserved(&s, OUT, 46);
            let shrunk = s.wait_window(|w| w.app_id == "red" && w.frame.height == 720 - 46);
            assert!(shrunk.maximized, "{shrunk:?}");
            let (new_panel, new_auth) = wait_until("both helpers to run again", PATIENCE, || {
                let stats = s.ctl().request("panel-stats", json!({})).ok()?;
                let stats: skarn_e2e::testctl::PanelStats = serde_json::from_value(stats).ok()?;
                (stats.helpers.panel.state == "running" && stats.helpers.auth.state == "running")
                    .then_some((stats.helpers.panel.pid?, stats.helpers.auth.pid?))
            });
            assert_ne!(new_panel, panel);
            assert_ne!(new_auth, auth);
            wait_until("the names to be owned again", PATIENCE, || {
                (owners(&s, &[NOTIFICATIONS, WATCHER]) == vec![Some(new_panel), Some(new_panel)]).then_some(())
            });
            Ok(())
        }
    }

    scenario! {
        /// PN-5: a fullscreen window: no bar pixels on that output, and its frame counter does not
        /// grow while the panel's clock passes a minute (14:05:58 running).
        fn pn_5_a_fullscreen_output_does_not_render_for_the_clock() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.anchor(OUT, "clock");
            let _full = s.solid_window_with("full", [0, 160, 80], &["--fullscreen"]);
            s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible);
            wait_until("the bar to hide", PATIENCE, || s.panel_layout(OUT).bar.is_none().then_some(()));
            s.park_pointer();
            s.wait_idle();
            let strip = s.readback(OUT, Some(LogicalRect::new(0, 674, 1280, 46)));
            assert!(strip.all_near(Rgb(0, 160, 80), 0), "bar pixels under a fullscreen window: {}", strip.describe());

            s.set_wall_clock(WallClockSet::at(CLOCK_1405 + 48_000));
            s.wait_idle();
            let before = s.panel_stats().frames_of(OUT);
            // The minute changes two seconds in; the one sleep: nothing may happen.
            std::thread::sleep(Duration::from_secs(4));
            let after = s.panel_stats().frames_of(OUT);
            assert_eq!(after, before, "the fullscreen output rendered {} frames for the clock", after - before);
            assert!(s.panel_layout(OUT).bar.is_none());
            Ok(())
        }
    }

    scenario! {
        /// PN-6: two outputs each get a bar; with `outputs = ["HEADLESS-2"]` only HEADLESS-2 does,
        /// and HEADLESS-1's work area is its whole output.
        fn pn_6_the_bar_follows_the_outputs_setting() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new()
                .no_outputs()
                .output("HEADLESS-1", 1280, 720, 60)
                .output("HEADLESS-2", 1280, 720, 60)
                .panel()
                .config(COLOURS)
                .start()?;
            for name in ["HEADLESS-1", "HEADLESS-2"] {
                let (_, bar) = wait_bar(&s, name);
                assert_eq!(bar, LogicalRect::new(0, 674, 1280, 46), "{name}");
                wait_reserved(&s, name, 46);
            }

            edit_config(&s, |config| {
                config["panel"]
                    .as_table_mut()
                    .unwrap()
                    .insert("outputs".into(), toml::Value::Array(vec!["HEADLESS-2".into()]));
            });
            wait_until("HEADLESS-1 to lose its bar", PATIENCE, || {
                s.panel_layout("HEADLESS-1").bar.is_none().then_some(())
            });
            wait_reserved(&s, "HEADLESS-1", 0);
            let first = output(&s, "HEADLESS-1");
            assert_eq!(first.work_area, first.logical);
            let (_, bar) = wait_bar(&s, "HEADLESS-2");
            assert_eq!(bar, LogicalRect::new(0, 674, 1280, 46));
            wait_reserved(&s, "HEADLESS-2", 46);
            Ok(())
        }
    }

    /// `skarn --check-config <config>` on the config text written to a file of its own, in an
    /// environment of its own (no display, no session): its report (stderr), and whether it
    /// succeeded.
    fn check_config(text: &str, root: &Path) -> (String, bool) {
        let path = root.join("config.toml");
        std::fs::write(&path, text).expect("cannot write the config to check");
        let output = std::process::Command::new(session::workspace_bin("skarn"))
            .arg("--check-config")
            .arg(&path)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("LC_ALL", "C.UTF-8")
            .output()
            .expect("cannot run skarn --check-config");
        // The report goes to stderr, after a debug line of the keyboard's detection.
        (
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.success(),
        )
    }

    scenario! {
        /// PN-48: `skarn --check-config` on `config.example.toml` and on a config with `panel =
        /// true` and `startup = ["qs -c skarn", "mako"]`: exit 0, the panel's lines in 04 §1.7's
        /// order, and for the second two `note:` lines (and none for the first).
        fn pn_48_check_config_reports_the_panel() -> Result<(), Skip> {
            gate()?;
            let root = tempfile::tempdir().expect("no temporary directory");
            let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("config.example.toml");
            let (text, ok) = check_config(&std::fs::read_to_string(&example).expect("config.example.toml"), root.path());
            assert!(ok, "--check-config failed on config.example.toml:\n{text}");
            let order = [
                "  general:",
                "  panel:",
                "  panel.launcher:",
                "  panel.weather:",
                "  panel.notifications:",
                "  panel.clipboard:",
                "  panel.wallpaper:",
                "  panel.mixer:",
                "  panel.tray:",
                "  panel.system_monitor:",
                "  panel helpers:",
                "  idle:",
                "  lock:",
                "  decorations colours:",
            ];
            let mut from = 0;
            for prefix in order {
                let at = text
                    .lines()
                    .enumerate()
                    .skip(from)
                    .find_map(|(n, line)| line.starts_with(prefix).then_some(n))
                    .unwrap_or_else(|| panic!("no {prefix:?} line after line {from}:\n{text}"));
                from = at + 1;
            }
            assert!(!text.lines().any(|line| line.trim_start().starts_with("note:")), "notes with the panel off:\n{text}");

            let (text, ok) = check_config(
                "[general]\npanel = true\nstartup = [\"qs -c skarn\", \"mako\"]\n",
                root.path(),
            );
            assert!(ok, "--check-config failed:\n{text}");
            let notes: Vec<&str> = text.lines().filter(|line| line.trim_start().starts_with("note:")).collect();
            assert_eq!(notes.len(), 2, "{text}");
            assert!(notes[0].contains("qs -c skarn"), "{notes:?}");
            assert!(notes[1].contains("mako") || notes[1].contains("notification daemon"), "{notes:?}");
            assert!(text.lines().any(|line| line.starts_with("  panel: position=")), "{text}");
            Ok(())
        }
    }

    scenario! {
        /// PN-49: `height = 60` saved while running: the strip is 60 rows and the maximised
        /// window follows; then `height = 20` (below the 32 minimum): the value is logged with
        /// its line and the strip stays 60.
        fn pn_49_the_bar_height_follows_the_file() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            wait_reserved(&s, OUT, 46);
            edit_config(&s, |config| {
                config["panel"].as_table_mut().unwrap().insert("height".into(), 60.into());
            });
            wait_reserved(&s, OUT, 60);
            let (_, bar) = wait_bar(&s, OUT);
            assert_eq!(bar, LogicalRect::new(0, 660, 1280, 60));
            let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.frame.height == 660);
            assert_eq!(window.frame.y + window.frame.height, 660, "{window:?}");

            edit_config(&s, |config| {
                config["panel"].as_table_mut().unwrap().insert("height".into(), 20.into());
            });
            let logged = wait_until("the refused height in the log", PATIENCE, || {
                let lines = s.logs_contain("height");
                lines.into_iter().find(|line| line.contains("20") && line.contains("line"))
            });
            eprintln!("the log says: {logged}");
            s.wait_idle();
            let (_, bar) = wait_bar(&s, OUT);
            assert_eq!(bar, LogicalRect::new(0, 660, 1280, 60), "the refused height changed the bar");
            wait_reserved(&s, OUT, 60);
            Ok(())
        }
    }

    /// The tray's cells (`tray:<n>`) of `layout`.
    fn tray_cells(layout: &PanelLayout) -> Vec<&Anchor> {
        layout
            .anchors
            .iter()
            .filter(|anchor| anchor.key.starts_with("tray:"))
            .collect()
    }

    /// Whether the differences between two readbacks of the same strip lie inside `rect` (bar-local,
    /// logical at scale 1, grown by 2), with the first few that do not.
    fn changed_outside(before: &Image, after: &Image, rect: LogicalRect) -> Vec<(u32, u32)> {
        before.differences(after, 0, |x, y| {
            let (x, y) = (x as i32, y as i32);
            x >= rect.x - 2 && x < rect.x + rect.width + 2 && y >= rect.y - 2 && y < rect.y + rect.height + 2
        })
    }

    /// Writes an executable shell script.
    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/sh\n{body}\n")).expect("cannot write the script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("cannot make it executable");
    }

    scenario! {
        /// PN-33: a tray item and a notification in the history, `kill -9` of the panel helper:
        /// the bar stays drawn (the strip outside the tray unchanged) and the tray cell goes
        /// `stale`; within 3 s the helper `running` again with a new pid and `restarts = 1`,
        /// owning `org.freedesktop.Notifications`, the tray item back (re-registered), the history
        /// still holding the notification (from disk), and a new `Notify` returning a greater id.
        fn pn_33_a_killed_panel_helper_comes_back_with_its_state() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            let item = skarn_testkit::FakeSniItem::start(
                s.bus_address(),
                skarn_testkit::SniOptions {
                    icon: skarn_testkit::SniIcon::Pixmap([255, 0, 0]),
                    ..Default::default()
                },
            );
            item.wait_registrations(1);
            let notifier = skarn_testkit::NotifyClient::connect(s.bus_address());
            let first = notifier.notify("fixture", "Hello", "World");
            wait_until("the bell to count the notification", PATIENCE, || {
                (label(&s, OUT, "notifications").as_deref() == Some("1")).then_some(())
            });
            let cell = wait_until("the tray item's cell", PATIENCE, || {
                let layout = s.panel_layout(OUT);
                tray_cells(&layout).first().map(|cell| cell.rect)
            });
            let (_, bar) = wait_bar(&s, OUT);
            let old = s.helper_pid(HelperKind::Panel).expect("the panel helper's pid");
            // Toasts and hover states are over before the picture the scenario compares with.
            s.park_pointer();
            wait_until("the toast to go", Duration::from_secs(12), || s.panel_layout(OUT).toasts.is_empty().then_some(()));
            s.wait_idle();
            let before = s.readback(OUT, Some(bar));

            rustix::process::kill_process(rustix::process::Pid::from_raw(old as i32).unwrap(), rustix::process::Signal::KILL)
                .expect("cannot kill the panel helper");
            let killed = Instant::now();
            // The bar is still drawn at once: the link's loss removes the helper's data, not the bar.
            let after = s.readback(OUT, Some(bar));
            let layout = s.panel_layout(OUT);
            assert!(layout.bar.is_some(), "the bar went with the helper: {layout:?}");
            assert!(
                killed.elapsed() < Duration::from_millis(500),
                "the check took {:?}: too slow to be the moment after the kill",
                killed.elapsed()
            );
            let tray_cell = LogicalRect::new(cell.x, cell.y - bar.y, cell.width, cell.height);
            let moved = changed_outside(&before, &after, tray_cell);
            assert!(moved.is_empty(), "{} pixels changed outside the tray after the kill, the first {:?}", moved.len(), &moved[..moved.len().min(8)]);
            wait_until("the tray cell to show stale", PATIENCE, || {
                let layout = s.panel_layout(OUT);
                tray_cells(&layout).iter().any(|cell| cell.is("stale")).then_some(())
            });

            // Within 3 s of the kill: a new helper, running.
            let (new, restarts) = wait_until("the helper to run again", Duration::from_secs(3), || {
                let stats = s.panel_stats();
                let helper = stats.helpers.panel;
                (helper.state == "running" && helper.pid.is_some_and(|pid| pid != old))
                    .then(|| (helper.pid.unwrap(), helper.restarts))
            });
            eprintln!("the helper was running again {:?} after the kill", killed.elapsed());
            assert_eq!(restarts, 1);
            wait_until("the new helper to own the names", PATIENCE, || {
                (owners(&s, &[NOTIFICATIONS, WATCHER]) == vec![Some(new), Some(new)]).then_some(())
            });
            item.wait_registrations(2);
            wait_until("the tray item back and fresh", PATIENCE, || {
                let layout = s.panel_layout(OUT);
                let cells = tray_cells(&layout);
                (cells.len() == 1 && !cells[0].is("stale")).then_some(())
            });
            wait_until("the history to hold the notification again", PATIENCE, || {
                (label(&s, OUT, "notifications").as_deref() == Some("1")).then_some(())
            });
            let second = notifier.notify("fixture", "Again", "Later");
            assert!(second > first, "the new notification's id {second} is not above the old {first}");
            wait_until("the bell to count both", PATIENCE, || {
                (label(&s, OUT, "notifications").as_deref() == Some("2")).then_some(())
            });
            Ok(())
        }
    }

    scenario! {
        /// PN-34: `SKARN_PANEL_HELPER` a script that exits 2 (the code for a build that does not
        /// match): the helper's state is `outdated`, it is not restarted within 5 s, the bar is
        /// drawn without it, and one line of the log says why.
        fn pn_34_a_helper_that_cannot_run_is_not_restarted() -> Result<(), Skip> {
            gate()?;
            let dir = tempfile::tempdir().expect("no temporary directory");
            let script = dir.path().join("helper.sh");
            let starts = dir.path().join("starts");
            write_script(&script, &format!("echo started >> {}\nexit 2", starts.display()));
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .skarn_env("SKARN_PANEL_HELPER", script.clone())
                .without_helper_wait()
                .start()?;
            wait_until("the helper to be outdated", PATIENCE, || {
                (s.panel_stats().helpers.panel.state == "outdated").then_some(())
            });
            // The one sleep: nothing may happen for five seconds.
            std::thread::sleep(Duration::from_secs(5));
            let stats = s.panel_stats();
            assert_eq!(stats.helpers.panel.state, "outdated", "{stats:?}");
            assert_eq!(stats.helpers.panel.restarts, 0, "{stats:?}");
            assert_eq!(std::fs::read_to_string(&starts).unwrap().lines().count(), 1, "the script was started again");
            wait_bar(&s, OUT);
            let says = s.logs_contain("panel helper cannot run in this session");
            assert_eq!(says.len(), 1, "{says:?}");
            assert!(says[0].contains("exit code 2"), "{says:?}");
            Ok(())
        }
    }

    scenario! {
        /// PN-34b: a script that records its start and exits 1 is restarted after about 1 s, then
        /// about 2 s (`RestartPolicy`'s delays; the give-up after five restarts is its unit
        /// tests', not waited for).
        fn pn_34b_a_failing_helper_is_restarted_with_growing_delays() -> Result<(), Skip> {
            gate()?;
            let dir = tempfile::tempdir().expect("no temporary directory");
            let script = dir.path().join("helper.sh");
            let starts = dir.path().join("starts");
            write_script(&script, &format!("date +%s%N >> {}\nexit 1", starts.display()));
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .skarn_env("SKARN_PANEL_HELPER", script.clone())
                .without_helper_wait()
                .start()?;
            let times = wait_until("three starts of the script", Duration::from_secs(10), || {
                let text = std::fs::read_to_string(&starts).unwrap_or_default();
                let times: Vec<f64> = text.lines().filter_map(|line| line.trim().parse::<f64>().ok()).collect();
                (times.len() >= 3).then_some(times)
            });
            let gaps: Vec<f64> = times.windows(2).map(|pair| (pair[1] - pair[0]) / 1e9).collect();
            eprintln!("the restarts came {gaps:?} s apart");
            assert!((0.9..1.9).contains(&gaps[0]), "the first restart came after {} s: {gaps:?}", gaps[0]);
            assert!((1.9..3.2).contains(&gaps[1]), "the second restart came after {} s: {gaps:?}", gaps[1]);
            assert_ne!(s.panel_stats().helpers.panel.state, "outdated");
            Ok(())
        }
    }

    /// The port under test: `$SKARN_E2E_QS_CONFIG` (`make e2e` exports it), never the user's live
    /// `~/.config/quickshell/skarn`, which the scenarios of the native panel must not read. A
    /// skip without it.
    fn port_config() -> Result<std::path::PathBuf, Skip> {
        match std::env::var_os(quickshell::CONFIG_VAR) {
            Some(dir) if Path::new(&dir).join("shell.qml").is_file() => Ok(dir.into()),
            _ => Err(tools::skip(format!(
                "{} names no port export (make e2e sets it)",
                quickshell::CONFIG_VAR
            ))),
        }
    }

    /// The QML problems in the port's log that are not S1's expected ones or a name the native
    /// panel owns already.
    fn port_problems(s: &Session) -> Vec<String> {
        let log = s.qs_log();
        quickshell::log_problems(&log)
            .into_iter()
            .filter(|line| !line.contains("already owned") && !line.contains("already exists"))
            .map(str::to_owned)
            .collect()
    }

    scenario! {
        /// PN-38: a `[general] startup` command that asks the bus who owns the panel's names finds
        /// the panel helper: the startup gate held it back until the names were owned, and the
        /// polkit agent registered before it ran.
        fn pn_38_startup_commands_run_after_the_panel_owns_its_names() -> Result<(), Skip> {
            gate()?;
            let dir = tempfile::tempdir().expect("no temporary directory");
            let out = dir.path().join("owners");
            let started = dir.path().join("started");
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .startup(&format!(
                    "date +%s%N > {}; e2e-probe bus-owners --out {} {NOTIFICATIONS} {WATCHER}",
                    started.display(),
                    out.display()
                ))
                .start()?;
            let text = wait_until("the probe's answer", PATIENCE, || std::fs::read_to_string(&out).ok());
            let panel = s.helper_pid(HelperKind::Panel).expect("the panel helper's pid");
            assert_eq!(text, format!("{NOTIFICATIONS} {panel}\n{WATCHER} {panel}\n"));

            // The agent registered before the probe was started (both clocks mapped to the epoch).
            let probe_start: i128 = std::fs::read_to_string(&started).unwrap().trim().parse().unwrap();
            let agents = s.polkit().agents();
            assert_eq!(agents.len(), 1, "{agents:?}");
            let now_epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i128;
            let registered = now_epoch - agents[0].at.elapsed().as_nanos() as i128;
            assert!(registered < probe_start, "the agent registered {} ms after the startup command began", (registered - probe_start) / 1_000_000);
            Ok(())
        }
    }

    scenario! {
        /// PN-39: the session bus could activate `org.freedesktop.Notifications` (a service file
        /// whose program writes a canary), and a startup command sends a notification at once:
        /// the gate held it until the panel owned the name, so the notification is in the history
        /// and the canary never starts.
        fn pn_39_a_startup_notification_does_not_activate_another_server() -> Result<(), Skip> {
            gate()?;
            tools::require_tool("notify-send")?;
            let dir = tempfile::tempdir().expect("no temporary directory");
            let canary = dir.path().join("canary");
            let exec = format!("{} canary {}", session::workspace_bin("e2e-probe").display(), canary.display());
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .bus_service(NOTIFICATIONS, &exec)
                .startup("notify-send -a startup Startup 'sent at once'")
                .start()?;
            wait_until("the notification in the history", PATIENCE, || {
                (label(&s, OUT, "notifications").as_deref() == Some("1")).then_some(())
            });
            // Two seconds for a late activation to show; the one sleep.
            std::thread::sleep(Duration::from_secs(2));
            assert!(!canary.exists(), "the bus started the canary: another server was activated");
            let panel = s.helper_pid(HelperKind::Panel).unwrap();
            assert_eq!(owners(&s, &[NOTIFICATIONS]), vec![Some(panel)]);
            Ok(())
        }
    }

    scenario! {
        /// PN-40: the port started after the helpers run leaves them their names; it logs no QML
        /// error beyond S1's expected ones; a maximised window ends above both bars, and the
        /// native bar's top rows still show `panel_background` (zone option A: the port's bar is
        /// drawn over the lower part of the native one).
        fn pn_40_the_port_and_the_native_panel_coexist() -> Result<(), Skip> {
            gate()?;
            let port = port_config()?;
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .config(COLOURS)
                .quickshell_config(&port)
                .start()?;
            let panel = s.helper_pid(HelperKind::Panel).unwrap();
            let theirs = s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
            assert_eq!(owners(&s, &[NOTIFICATIONS, WATCHER]), vec![Some(panel), Some(panel)]);
            assert!(s.qs_pid().is_some(), "the port did not stay up:\n{}", s.qs_log());
            let problems = port_problems(&s);
            assert!(problems.is_empty(), "the port logged problems: {problems:#?}");

            let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
            let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.visible);
            let (_, bar) = wait_bar(&s, OUT);
            let bottom = window.frame.y + window.frame.height;
            eprintln!("the window ends at {bottom}; the native bar {bar:?}; the port's {:?} (zone {})", theirs.geometry, theirs.exclusive_zone);
            assert!(bottom <= bar.y, "the window reaches into the native bar: {window:?} over {bar:?}");
            assert!(bottom <= theirs.geometry.y, "the window reaches into the port's bar: {window:?} over {theirs:?}");

            // Option A: the native bar's rows above the port's bar are the panel's own.
            let visible = theirs.geometry.y - bar.y;
            assert!(visible >= 4, "the port's bar {:?} covers the native one {bar:?}", theirs.geometry);
            s.park_pointer();
            s.wait_idle();
            let layout = s.panel_layout(OUT);
            let strip = s.readback(OUT, Some(LogicalRect::new(0, bar.y, bar.width, visible)));
            check_strip(&strip, 1.0, &anchor_rects(&layout, bar.y), DESKTOP, config_colour(&s, "decorations.panel_divider"));
            Ok(())
        }
    }

    scenario! {
        /// PN-41: with `panel = false` the port is S1's: it owns `org.freedesktop.Notifications`
        /// and no helper runs.
        fn pn_41_the_port_alone_owns_the_names_with_the_panel_off() -> Result<(), Skip> {
            gate()?;
            let port = port_config()?;
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .config("[general]\npanel = false\n")
                .quickshell_config(&port)
                .start()?;
            s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
            let qs = s.qs_pid().expect("the port is not running");
            let owner = wait_until("the port to own the notification name", PATIENCE, || {
                owners(&s, &[NOTIFICATIONS])[0]
            });
            // `qs` may be a wrapper of the process that owns the name: it or one of its children.
            let mut family = vec![qs];
            family.extend(s.process_tree().into_iter().filter(|pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|stat| stat.rsplit(')').next().and_then(|rest| rest.split_whitespace().nth(1).map(str::to_owned)))
                    .is_some_and(|ppid| ppid == qs.to_string())
            }));
            assert!(family.contains(&owner), "the name's owner {owner} is not the port ({family:?})");
            let names: Vec<String> = s.process_tree().into_iter().filter_map(comm).collect();
            assert!(
                !names.iter().any(|name| name.starts_with("skarn-panel") || name.starts_with("skarn-auth")),
                "a helper runs with the panel off: {names:?}"
            );
            assert!(no_panel(&s, OUT));
            Ok(())
        }
    }

    scenario! {
        /// PN-42: PN-40, then `panel = false` saved: the helpers exit, their names are free, and the
        /// port keeps running untouched.
        fn pn_42_switching_the_panel_off_leaves_the_port_alone() -> Result<(), Skip> {
            gate()?;
            let port = port_config()?;
            let s = SessionBuilder::new()
                .no_outputs()
                .output(OUT, 1280, 720, 60)
                .panel()
                .quickshell_config(&port)
                .start()?;
            s.ipc().wait_for_layer(|layer| layer.namespace == "quickshell-bar", PATIENCE);
            let qs = s.qs_pid().expect("the port is not running");
            let (panel, auth) = (s.helper_pid(HelperKind::Panel).unwrap(), s.helper_pid(HelperKind::Auth).unwrap());

            set_panel(&s, false);
            wait_until("the helpers to exit", Duration::from_secs(3), || (!alive(panel) && !alive(auth)).then_some(()));
            wait_until("the names to be free", PATIENCE, || {
                let owners = owners(&s, &[NOTIFICATIONS, WATCHER]);
                // The port takes them over when they are free (its own server); what matters is that
                // the helper is not the owner any more.
                (!owners.contains(&Some(panel))).then_some(())
            });
            s.wait_idle();
            assert_eq!(s.qs_pid(), Some(qs), "the port was restarted");
            assert!(alive(qs), "the port died with the panel");
            assert!(s.ipc().layers().iter().any(|layer| layer.namespace == "quickshell-bar"), "the port's bar went");
            Ok(())
        }
    }

    scenario! {
        /// PN-50: the panel helper's environment holds the session's private buses, none of the
        /// variables that lead back to the user's session (`dirs::NEVER`), and no `WAYLAND_DISPLAY`,
        /// `DISPLAY` or `SKARN_SOCKET` (PN-55). skarn-auth is undumpable, so its environment cannot be
        /// read; its buses are the same variables by construction.
        fn pn_50_the_helpers_environment_is_private() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().no_outputs().output(OUT, 1280, 720, 60).panel().pipewire().start()?;
            let panel = s.helper_pid(HelperKind::Panel).expect("the panel helper's pid");
            let env = session::environ(panel).expect("the panel helper's environment");
            let get = |name: &str| env.get(std::ffi::OsStr::new(name)).and_then(|value| value.to_str());
            assert_eq!(get("DBUS_SYSTEM_BUS_ADDRESS"), s.system_bus_address());
            assert_eq!(get("DBUS_SESSION_BUS_ADDRESS"), Some(s.bus_address()));
            assert_ne!(get("DBUS_SYSTEM_BUS_ADDRESS"), Some("unix:path=/run/dbus/system_bus_socket"));
            for name in dirs::NEVER {
                assert!(!env.contains_key(std::ffi::OsStr::new(name)), "the helper's environment has {name}");
            }
            Ok(())
        }
    }

    scenario! {
        /// PN-55: neither helper's environment leads to the compositor's own displays: no
        /// `WAYLAND_DISPLAY`, `DISPLAY` or `SKARN_SOCKET`, though the session has all three for the
        /// clients it starts (Skarn's XWayland and its IPC socket).
        fn pn_55_the_helpers_do_not_inherit_the_compositors_sockets() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().no_outputs().output(OUT, 1280, 720, 60).panel().xwayland().start()?;
            let panel = s.helper_pid(HelperKind::Panel).expect("the panel helper's pid");
            assert!(s.x_display().is_some(), "the session has no XWayland display to leak");
            let env = session::environ(panel).expect("the panel helper's environment");
            for name in ["WAYLAND_DISPLAY", "DISPLAY", "SKARN_SOCKET", "WAYLAND_SOCKET"] {
                assert!(!env.contains_key(std::ffi::OsStr::new(name)), "the panel helper's environment has {name}");
            }
            // A client of the session does get them, so the check above is not vacuous.
            let client = s.spawn(&["e2e-probe", "outputs"]);
            let _ = client;
            let clients = s.env();
            let has = |name: &str| clients.iter().any(|(key, _)| key == std::ffi::OsStr::new(name));
            assert!(has("WAYLAND_DISPLAY"), "a client of the session has no WAYLAND_DISPLAY");
            Ok(())
        }
    }

    scenario! {
        /// PN-52: a server that owns `org.freedesktop.Notifications` before the panel starts: the
        /// panel helper reports `taken`; when that server exits the helper owns the name within a
        /// second.
        fn pn_52_a_taken_notification_name_is_claimed_when_it_is_freed() -> Result<(), Skip> {
            gate()?;
            let s = SessionBuilder::new().no_outputs().output(OUT, 1280, 720, 60).panel().start()?;
            set_panel(&s, false);
            wait_until("the names to be free", PATIENCE, || {
                (owners(&s, &[NOTIFICATIONS]) == vec![None]).then_some(())
            });
            let fake = skarn_e2e::services::FakeService::notifications(s.bus_address());
            set_panel(&s, true);
            let value = wait_until("the notifications service to report taken", PATIENCE, || {
                let stats: skarn_e2e::testctl::PanelStats =
                    serde_json::from_value(s.ctl().request("panel-stats", json!({})).ok()?).ok()?;
                let value = stats.helpers.panel.services.get("notifications")?.clone();
                (stats.helpers.panel.state == "running" && value != "starting").then_some(value)
            });
            assert!(value.starts_with("taken:"), "the notifications service is {value:?}");
            drop(fake);
            let freed = Instant::now();
            wait_until("the helper to own the name", Duration::from_secs(1), || {
                let panel = s.helper_pid(HelperKind::Panel)?;
                (owners(&s, &[NOTIFICATIONS]) == vec![Some(panel)]).then_some(())
            });
            eprintln!("the helper owned the name {:?} after the other server left", freed.elapsed());
            wait_until("the service to say owned", PATIENCE, || {
                (s.panel_stats().helpers.panel.services.get("notifications").map(String::as_str) == Some("owned")).then_some(())
            });
            Ok(())
        }
    }

    /// The CPU time (user + system, in clock ticks) a process has used, from `/proc/<pid>/stat`.
    fn cpu_ticks(pid: u32) -> u64 {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_else(|err| panic!("no stat for {pid}: {err}"));
        // After the command name (which may hold spaces): the state is field 3, utime 14, stime 15.
        let rest: Vec<&str> = stat.rsplit(')').next().unwrap().split_whitespace().collect();
        rest[11].parse::<u64>().unwrap() + rest[12].parse::<u64>().unwrap()
    }

    /// A moment's counters of the panel, for a scenario that measures what happens between two.
    #[derive(Clone, Debug)]
    struct Counters {
        frames: u64,
        wakeups: u64,
        packets_in: u64,
        packets_out: u64,
        ticks: (u64, u64),
    }

    fn counters(s: &Session) -> Counters {
        let stats = s.panel_stats();
        let (panel, auth) = (stats.helpers.panel.pid.unwrap(), stats.helpers.auth.pid.unwrap());
        Counters {
            frames: stats.frames_of(OUT),
            wakeups: stats.timer_wakeups,
            packets_in: stats.helpers.panel.packets_in,
            packets_out: stats.helpers.panel.packets_out,
            ticks: (cpu_ticks(panel), cpu_ticks(auth)),
        }
    }

    /// Waits until nothing of the panel's counters moved for a second (a session settling after
    /// its start: icons, the first samples), then returns them.
    fn settled(s: &Session) -> Counters {
        s.wait_idle();
        let mut last = counters(s);
        let mut quiet_since = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(15);
        while quiet_since.elapsed() < Duration::from_secs(1) {
            assert!(Instant::now() < deadline, "the panel did not settle in 15 s: {last:?}");
            std::thread::sleep(Duration::from_millis(100));
            let now = counters(s);
            if (now.frames, now.wakeups, now.packets_in, now.packets_out)
                != (last.frames, last.wakeups, last.packets_in, last.packets_out)
            {
                quiet_since = Instant::now();
            }
            last = now;
        }
        last
    }

    /// The centre of `rect` on `output` in global coordinates.
    fn global_centre(s: &Session, output: &str, rect: LogicalRect) -> (f64, f64) {
        let (ox, oy) = s.output_origin(output);
        (
            ox + f64::from(rect.x) + f64::from(rect.width) / 2.0,
            oy + f64::from(rect.y) + f64::from(rect.height) / 2.0,
        )
    }

    /// Whether every rectangle of `damage` lies inside `rect` (grown by `slack` logical pixels).
    fn within(damage: &[LogicalRect], rect: LogicalRect, slack: i32) -> bool {
        damage.iter().all(|d| {
            d.x >= rect.x - slack
                && d.y >= rect.y - slack
                && d.x + d.width <= rect.x + rect.width + slack
                && d.y + d.height <= rect.y + rect.height + slack
        })
    }

    scenario! {
        /// PN-43: an idle panel does no work: over 5 s with the clock running, no pointer on the
        /// bar and no popup, no frame, no timer wakeup, no packet either way with the panel helper,
        /// and at most 2 ticks of CPU in each helper.
        fn pn_43_an_idle_panel_does_nothing() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.anchor(OUT, "clock");
            s.set_wall_clock(WallClockSet::at(CLOCK_1405));
            s.park_pointer();
            let before = settled(&s);
            std::thread::sleep(Duration::from_secs(5));
            let after = counters(&s);
            eprintln!("idle 5 s: {before:?} -> {after:?}");
            assert_eq!(after.frames, before.frames, "frames while idle");
            assert_eq!(after.wakeups, before.wakeups, "timer wakeups while idle");
            assert_eq!(after.packets_in, before.packets_in, "packets from the helper while idle");
            assert_eq!(after.packets_out, before.packets_out, "packets to the helper while idle");
            assert!(after.ticks.0 - before.ticks.0 <= 2, "the panel helper used {} ticks", after.ticks.0 - before.ticks.0);
            assert!(after.ticks.1 - before.ticks.1 <= 2, "skarn-auth used {} ticks", after.ticks.1 - before.ticks.1);
            Ok(())
        }
    }

    scenario! {
        /// PN-44: the clock at 14:05:58 and running: within 4 s exactly one frame on the output,
        /// at the minute, whose damage lies inside the clock's rectangle; the label becomes `14:06`.
        fn pn_44_the_minute_repaints_the_clock_only() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            let clock = s.anchor(OUT, "clock");
            s.park_pointer();
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            wait_until("14:05", PATIENCE, || (label(&s, OUT, "clock").as_deref() == Some("14:05")).then_some(()));
            settled(&s);
            s.set_wall_clock(WallClockSet::at(CLOCK_1405 + 48_000));
            let before = settled(&s);
            wait_until("the label to become 14:06", Duration::from_secs(4), || {
                (label(&s, OUT, "clock").as_deref() == Some("14:06")).then_some(())
            });
            s.wait_idle();
            let stats = s.panel_stats();
            assert_eq!(stats.frames_of(OUT) - before.frames, 1, "frames for the minute");
            let damage = stats.last_damage.get(OUT).cloned().unwrap_or_default();
            assert!(!damage.is_empty() && within(&damage, clock, 0), "the minute's damage {damage:?} is not inside the clock {clock:?}");
            Ok(())
        }
    }

    /// `HH:MM:SS` as seconds.
    fn seconds_of(label: &str) -> Option<i64> {
        let mut parts = label.split(':').map(|part| part.parse::<i64>().ok());
        Some(parts.next()?? * 3600 + parts.next()?? * 60 + parts.next()??)
    }

    scenario! {
        /// PN-45: the clock's tooltip open for 5 s: the timer wakes and the output renders once a
        /// second (5 ± 1 each), each frame's damage inside the tooltip, and the tooltip's label
        /// advances a second at a time.
        fn pn_45_an_open_clock_tooltip_ticks_once_a_second() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            let clock = s.anchor(OUT, "clock");
            s.set_wall_clock(WallClockSet::at(CLOCK_1405));
            let (x, y) = global_centre(&s, OUT, clock);
            settled(&s);
            s.ctl().pointer_move(x, y);
            let tooltip = wait_until("the clock's tooltip", PATIENCE, || {
                let layout = s.panel_layout(OUT);
                layout.anchor("tooltip").map(|anchor| (anchor.rect, anchor.label.clone()))
            });
            let first = tooltip.1.as_deref().and_then(seconds_of).expect("the tooltip's label is a time");
            let before = counters(&s);
            let mut damage_outside = Vec::new();
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(250));
                let stats = s.panel_stats();
                if let Some(damage) = stats.last_damage.get(OUT) {
                    if !within(damage, tooltip.0, 0) {
                        damage_outside.push(damage.clone());
                    }
                }
            }
            let after = counters(&s);
            let last = label(&s, OUT, "tooltip").as_deref().and_then(seconds_of).expect("the tooltip is gone");
            eprintln!("tooltip 5 s: {before:?} -> {after:?}, label {first} -> {last}");
            assert!((4..=6).contains(&(after.wakeups - before.wakeups)), "timer wakeups: {}", after.wakeups - before.wakeups);
            assert!((4..=6).contains(&(after.frames - before.frames)), "frames: {}", after.frames - before.frames);
            assert!(damage_outside.is_empty(), "damage outside the tooltip {:?}: {damage_outside:?}", tooltip.0);
            let advanced = last - first;
            assert!((4..=6).contains(&advanced), "the label advanced {advanced} s in 5 s");
            Ok(())
        }
    }

    scenario! {
        /// PN-46: the control centre open for 5 s: the helper's stats arrive at about 1 Hz (4…6
        /// samples, each an `Upsert` and a `Done`: 8…12 packets); closed, none arrive from 1.5 s after it closed.
        fn pn_46_nothing_is_sampled_while_nobody_looks() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            settled(&s);
            s.click_anchor(OUT, "control-centre");
            wait_until("the control centre", PATIENCE, || (!s.panel_layout(OUT).popups.is_empty()).then_some(()));
            let open_from = counters(&s);
            std::thread::sleep(Duration::from_secs(5));
            let open_to = counters(&s);
            let open = open_to.packets_in - open_from.packets_in;
            eprintln!("control centre open: {open} packets in 5 s");
            // A sample is two packets (the `Upsert` and its batch's `Done`): 1 Hz is 8…12 of them,
            // not the 4…6 the design counts.
            assert!((8..=12).contains(&open), "{open} packets while the control centre was open");

            s.ctl().tap("Escape");
            wait_until("the control centre to close", PATIENCE, || s.panel_layout(OUT).popups.is_empty().then_some(()));
            std::thread::sleep(Duration::from_millis(1500));
            let closed_from = counters(&s);
            std::thread::sleep(Duration::from_secs(5));
            let closed_to = counters(&s);
            assert_eq!(closed_to.packets_in, closed_from.packets_in, "packets while the control centre was closed");
            Ok(())
        }
    }

    scenario! {
        /// PN-47: 500 notifications back to back: at most one frame per refresh interval plus two
        /// over the burst, `max_apply_us` under 4 ms, the history holds the 200 newest and the
        /// bell counts `200`.
        fn pn_47_a_notification_flood_renders_once_per_refresh() -> Result<(), Skip> {
            gate()?;
            let s = one_output(1280, 720, 1.0, COLOURS)?;
            s.set_wall_clock(WallClockSet::at(CLOCK_1405).frozen());
            let notifier = skarn_testkit::NotifyClient::connect(s.bus_address());
            settled(&s);
            let before = s.panel_stats().frames_of(OUT);
            let start = Instant::now();
            let ids: Vec<u32> = (0..500).map(|n| notifier.notify("flood", &format!("n{n}"), "body")).collect();
            wait_until("the bell to count 200", PATIENCE, || {
                (label(&s, OUT, "notifications").as_deref() == Some("200")).then_some(())
            });
            let elapsed = start.elapsed();
            let stats = s.panel_stats();
            let frames = stats.frames_of(OUT) - before;
            // 60 Hz: one frame per 16.7 ms.
            let allowed = (elapsed.as_secs_f64() * 60.0).ceil() as u64 + 2;
            eprintln!("500 notifications in {elapsed:?}: {frames} frames (at most {allowed}), max apply {} us", stats.max_apply_us);
            assert!(frames <= allowed, "{frames} frames in {elapsed:?} (at most {allowed})");
            assert!(stats.max_apply_us < 4000, "max_apply_us {}", stats.max_apply_us);
            // Every id is above the one before it, and the 200 newest are the ones kept.
            assert!(ids.windows(2).all(|pair| pair[1] > pair[0]), "{ids:?}");
            s.click_anchor(OUT, "notifications");
            let newest = format!("notification:{}", ids[499]);
            wait_until("the newest notification in the history", PATIENCE, || s.panel_layout(OUT).anchor(&newest).map(|_| ()));
            let layout = s.panel_layout(OUT);
            let oldest = format!("notification:{}", ids[0]);
            assert!(layout.anchor(&oldest).is_none(), "the oldest notification is still in the history");
            assert_eq!(label(&s, OUT, "notifications").as_deref(), Some("200"));
            Ok(())
        }
    }
}
