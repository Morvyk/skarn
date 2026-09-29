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

// ---- TEST.7 ----
//
// The component scenarios owed to CMP.3…CMP.13 (04 §2.7, contract A14): PN-7…PN-21, PN-23, PN-24,
// PN-53 and PN-54. They live in a module of their own with local helpers, so that TEST.6's and
// TEST.8's scenarios, appended in parallel, merge as plain appends.
//
// Every scenario runs on a 1280×720 output at scale 1 (`HEADLESS-1`), so logical and physical
// pixels are the same, with the wall clock frozen at 2026-09-27T14:05:10Z unless it says
// otherwise.
mod test7 {
    use std::time::Duration;

    use serde_json::json;
    use skarn_e2e::testctl::{Anchor, BTN_LEFT, BTN_RIGHT, PanelLayout, Press};
    use skarn_e2e::*;
    use skarn_testkit::mpris::{self, FakeMpris, MprisOptions};
    use skarn_testkit::notify::NotifyClient;
    use skarn_testkit::pipewire::{SINK_A, TestStream};
    use skarn_testkit::sni::{FakeSniItem, SniIcon, SniOptions};
    use zbus::zvariant::{OwnedValue, Value as Variant};

    /// The one output of every scenario here.
    const OUTPUT: &str = "HEADLESS-1";

    /// 2026-09-27T14:05:10Z in milliseconds since the epoch.
    const CLOCK_MS: i64 = 1_790_517_910_000;

    /// A panel session on a 1280×720 output at scale 1.
    fn builder() -> SessionBuilder {
        SessionBuilder::new().no_outputs().output(OUTPUT, 1280, 720, 60).panel()
    }

    /// Freezes the panel's wall clock at [`CLOCK_MS`].
    fn freeze_clock(s: &Session) {
        s.set_wall_clock(WallClockSet::at(CLOCK_MS).frozen());
    }

    /// The layout of the output now.
    fn layout(s: &Session) -> PanelLayout {
        s.panel_layout(OUTPUT)
    }

    /// Waits until the anchor `key` shows and returns it whole (label and states too).
    fn anchor(s: &Session, key: &str) -> Anchor {
        wait_until(&format!("the panel's anchor {key:?}"), PATIENCE, || {
            layout(s).anchor(key).cloned()
        })
    }

    /// Waits until the anchor `key` is gone.
    fn gone(s: &Session, key: &str) {
        wait_until(&format!("the panel's anchor {key:?} to go"), PATIENCE, || {
            layout(s).anchor(key).is_none().then_some(())
        });
    }

    /// Waits until no popup of `kind` is open (a popup's kind is the key of its first anchor,
    /// which is also its bar button's key, so `gone` cannot tell).
    fn popup_gone(s: &Session, kind: &str) {
        wait_until(&format!("the {kind} popup to close"), PATIENCE, || {
            layout(s).popup(kind).is_none().then_some(())
        });
    }

    /// Waits until `check` holds for the anchor `key`, and returns the anchor.
    fn anchor_where(s: &Session, key: &str, what: &str, check: impl Fn(&Anchor) -> bool) -> Anchor {
        wait_until(&format!("the anchor {key:?} to be {what}"), PATIENCE, || {
            layout(s).anchor(key).filter(|found| check(found)).cloned()
        })
    }

    /// The centre of `rect` in the global logical space.
    fn global(s: &Session, rect: LogicalRect) -> (f64, f64) {
        let (x, y) = s.output_origin(OUTPUT);
        (
            x + f64::from(rect.x) + f64::from(rect.width) / 2.0,
            y + f64::from(rect.y) + f64::from(rect.height) / 2.0,
        )
    }

    /// Puts the pointer on the anchor `key` (waiting for it) and returns the anchor.
    fn hover(s: &Session, key: &str) -> Anchor {
        let found = anchor(s, key);
        let (x, y) = global(s, found.rect);
        s.ctl().pointer_move(x, y);
        found
    }

    /// Left-clicks the anchor `key` and returns it.
    fn click(s: &Session, key: &str) -> Anchor {
        let found = hover(s, key);
        s.ctl().pointer_button(BTN_LEFT, Press::Tap);
        found
    }

    /// Right-clicks the anchor `key` and returns it.
    fn right_click(s: &Session, key: &str) -> Anchor {
        let found = hover(s, key);
        s.ctl().pointer_button(BTN_RIGHT, Press::Tap);
        found
    }

    /// Moves the pointer to the top-left corner, where nothing of the panel is.
    fn park(s: &Session) {
        s.ctl().pointer_move(2.0, 2.0);
    }

    /// The bar's rectangle, once it shows.
    fn bar(s: &Session) -> LogicalRect {
        wait_until("the bar", PATIENCE, || layout(s).bar)
    }

    /// The label of the anchor `key`, once it shows.
    fn label(s: &Session, key: &str) -> String {
        anchor(s, key).label.unwrap_or_default()
    }

    scenario! {
        /// PN-7: resting on the clock for 500 ms shows its tooltip, the time with seconds, above
        /// the clock with its bottom edge 5 px above the bar.
        fn pn_7_the_clock_shows_a_tooltip() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            freeze_clock(&s);
            let clock = hover(&s, "clock");
            let tooltip = anchor(&s, "tooltip");
            assert_eq!(tooltip.label.as_deref(), Some("14:05:10"), "{tooltip:?}");
            let bar = bar(&s);
            assert_eq!(tooltip.rect.y + tooltip.rect.height, bar.y - 5, "{tooltip:?} over {bar:?}");
            assert!(tooltip.rect.y + tooltip.rect.height <= clock.rect.y, "{tooltip:?} above {clock:?}");
            assert!(tooltip.rect.x + tooltip.rect.width <= 1280, "{tooltip:?}");
            // Leaving the clock takes it away.
            park(&s);
            gone(&s, "tooltip");
            Ok(())
        }
    }

    scenario! {
        /// PN-8: a click on the clock opens the calendar with the date in its header, the ISO weeks
        /// of the month's six rows and the day selected; Page Down shows October and Esc closes
        /// the calendar, so the clock is no longer open.
        fn pn_8_the_clock_opens_the_calendar() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            freeze_clock(&s);
            click(&s, "clock");
            let calendar = anchor(&s, "calendar");
            assert_eq!(calendar.label.as_deref(), Some("Sunday 27 September 2026"), "{calendar:?}");
            assert_eq!(label(&s, "calendar:header"), "Sunday 27 September 2026");
            assert!(anchor(&s, "clock").is("open"), "the clock is not open");
            for week in 36..=41 {
                anchor(&s, &format!("calendar:week:{week}"));
            }
            assert!(anchor(&s, "calendar:day:2026-09-27").is("selected"));
            // A popup opened by a click takes the keyboard at the next host flush.
            s.wait_idle();
            s.ctl().tap("Page_Down");
            anchor_where(&s, "calendar:month", "October", |a| a.label.as_deref() == Some("October 2026"));
            assert!(anchor(&s, "calendar:day:2026-10-27").is("selected"));
            s.ctl().tap("Escape");
            gone(&s, "calendar");
            let clock = anchor_where(&s, "clock", "closed", |a| !a.is("open"));
            assert_eq!(clock.label.as_deref(), Some("14:05"));
            Ok(())
        }
    }

    scenario! {
        /// PN-12b: the workspace pills sit between the launcher and the divider, and a click on
        /// `pill:2` shows workspace 2 (the IPC's workspace event).
        fn pn_12b_the_workspace_pills_switch_workspaces() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            s.require_ipc()?;
            let ipc = s.ipc();
            // Workspace 2 exists once it has been shown; go back to 1.
            ipc.action(json!({"focus-workspace": 2})).expect("focus-workspace 2");
            ipc.action(json!({"focus-workspace": 1})).expect("focus-workspace 1");
            let launcher = anchor(&s, "launcher");
            let one = anchor(&s, "pill:1");
            let two = anchor(&s, "pill:2");
            assert!(launcher.rect.x + launcher.rect.width <= one.rect.x, "{launcher:?} before {one:?}");
            assert!(one.rect.x + one.rect.width <= two.rect.x, "{one:?} before {two:?}");
            let mark = ipc.mark();
            click(&s, "pill:2");
            ipc.wait_for_after(
                mark,
                |e| {
                    (e["event"] == "workspace-changed" || e["event"] == "workspace-created")
                        && e["workspace"]["id"] == "2"
                        && e["workspace"]["active"] == true
                },
                PATIENCE,
            );
            Ok(())
        }
    }

    /// The launcher popup's card, once it is open.
    fn launcher_popup(s: &Session) -> LogicalRect {
        wait_until("the launcher popup", PATIENCE, || {
            layout(s).popup("launcher").map(|popup| popup.rect)
        })
    }

    /// Opens the launcher with its bind and waits until its search field is there and the popup
    /// has taken the keyboard.
    fn open_launcher(s: &Session) {
        s.ctl().tap("Super+space");
        anchor(s, "launcher:search");
        s.wait_idle();
    }

    /// What `e2e-probe clip-get` reads from the selection.
    fn clip_get(s: &Session) -> Value {
        probes::run(s, &["clip-get"], PATIENCE)
            .pop()
            .expect("clip-get printed nothing")
    }

    /// Waits until the selection's text is `text`.
    fn wait_clipboard_text(s: &Session, text: &str) -> Value {
        wait_until(&format!("the selection to be {text:?}"), PATIENCE, || {
            let got = clip_get(s);
            (got["text"] == text).then_some(got)
        })
    }

    /// The URLs the session's fake `xdg-open` was given so far.
    fn opened_urls(s: &Session) -> Vec<String> {
        std::fs::read_to_string(&s.panel().dirs.opened_urls)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    scenario! {
        /// PN-9: `Super+Space` opens the launcher above its bar button (its left edge at least 8
        /// px in, its bottom 5 px above the bar); typing `fix` finds the fixture app, and Enter
        /// starts its window, which takes the keyboard focus, and closes the popup.
        fn pn_9_the_launcher_starts_an_application() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            s.require_ipc()?;
            let button = anchor(&s, "launcher");
            open_launcher(&s);
            let popup = launcher_popup(&s);
            let bar = bar(&s);
            assert!(popup.x >= 8, "{popup:?}");
            assert_eq!(popup.y + popup.height, bar.y - 5, "{popup:?} over {bar:?}");
            assert!(popup.x <= button.rect.x + 8 && popup.x >= button.rect.x - 8, "{popup:?} beside {button:?}");
            s.ctl().type_text("fix");
            let entry = anchor_where(&s, "launcher:app:fixture-app.desktop", "selected", |a| a.is("selected"));
            assert_eq!(entry.label.as_deref(), Some("Fixture App"));
            s.ctl().tap("Return");
            let window = s.wait_window(|w| w.app_id == "fixture-app" && w.visible);
            wait_until("the fixture window to have the focus", PATIENCE, || {
                s.ipc().windows().into_iter().find(|w| w.id == window.id).filter(|w| w.focused)
            });
            wait_until("the launcher popup to close", PATIENCE, || {
                layout(&s).popup("launcher").is_none().then_some(())
            });
            Ok(())
        }
    }

    scenario! {
        /// PN-10: with the built-in calculator, `1 + 5` shows the answer `6` in the result row and
        /// Enter copies it: the selection holds `6`.
        fn pn_10_the_launcher_calculates_and_copies() -> Result<(), Skip> {
            gate()?;
            let s = builder().config("[panel.launcher]\ncalculator = \"builtin\"\n").start()?;
            open_launcher(&s);
            s.ctl().type_text("1 + 5");
            let result = anchor_where(&s, "launcher:result", "answered", |a| a.label.as_deref() == Some("6"));
            assert!(result.is("selected"), "{result:?}");
            s.ctl().tap("Return");
            wait_clipboard_text(&s, "6");
            Ok(())
        }
    }

    scenario! {
        /// PN-11: a query the catalogue does not know offers the web search; Enter on it opens the
        /// search URL with the query percent-encoded (the session's `xdg-open` logs it).
        fn pn_11_the_launcher_searches_the_web() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            open_launcher(&s);
            s.ctl().type_text("wayland protocols");
            let web = anchor(&s, "launcher:web");
            if !web.is("selected") {
                s.ctl().tap("Down");
                anchor_where(&s, "launcher:web", "selected", |a| a.is("selected"));
            }
            s.ctl().tap("Return");
            let urls = wait_until("the search URL", PATIENCE, || {
                let urls = opened_urls(&s);
                (!urls.is_empty()).then_some(urls)
            });
            assert_eq!(urls, ["https://duckduckgo.com/?q=wayland%20protocols"]);
            Ok(())
        }
    }

    /// The keys of the bar's task cells (`task:<key>`, neither the overflow's nor a preview's).
    fn task_keys(s: &Session) -> Vec<String> {
        layout(s)
            .anchors
            .iter()
            .filter(|a| a.key.starts_with("task:"))
            .map(|a| a.key.clone())
            .collect()
    }

    /// The share of the pixels in `rect` (logical, on the output) near `colour`.
    fn share_of(s: &Session, rect: LogicalRect, colour: Rgb) -> f64 {
        s.readback(OUTPUT, Some(rect)).fraction(|pixel| pixel.near(colour, 24))
    }

    scenario! {
        /// PN-12: two windows of one app, one minimised and one on workspace 2, make one task cell;
        /// resting on it shows the preview with a block for each window whose picture is the
        /// window's colour (read from the display: captures show a placeholder), and a right click
        /// opens the menu with the entry's actions and `Close all windows`, which closes both.
        fn pn_12_the_task_cell_previews_and_closes_the_app() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            s.require_ipc()?;
            let _red = s.solid_window("fixture-app", [255, 0, 0]);
            let red = s.wait_window(|w| w.app_id == "fixture-app" && w.visible);
            let _blue = s.solid_window("fixture-app", [0, 0, 255]);
            let blue = s.wait_window(|w| w.app_id == "fixture-app" && w.id != red.id && w.visible);
            let ipc = s.ipc();
            ipc.action(json!({"minimize-window": {"id": red.id, "state": "on"}})).expect("minimize-window");
            ipc.action(json!({"move-window-to-workspace": {"id": blue.id, "workspace": 2, "follow": false}}))
                .expect("move-window-to-workspace");
            s.wait_window(|w| w.id == red.id && w.minimized && !w.visible);
            s.wait_window(|w| w.id == blue.id && w.workspace.as_deref() == Some("2") && !w.visible);

            let keys = wait_until("one task cell", PATIENCE, || {
                let keys = task_keys(&s);
                (keys.len() == 1).then_some(keys)
            });
            assert_eq!(keys.len(), 1, "{keys:?}");
            let cell = hover(&s, &keys[0]);
            let card = anchor(&s, "task-preview");
            let red_block = anchor(&s, &format!("task-preview:window:{}", red.id));
            let blue_block = anchor(&s, &format!("task-preview:window:{}", blue.id));
            assert!(card.rect.y + card.rect.height <= cell.rect.y, "{card:?} above {cell:?}");
            // The pictures are the windows' own colours, whichever way the thumbnails are drawn.
            wait_until("the red window's thumbnail", PATIENCE, || {
                (share_of(&s, red_block.rect, Rgb(255, 0, 0)) > 0.1).then_some(())
            });
            wait_until("the blue window's thumbnail", PATIENCE, || {
                (share_of(&s, blue_block.rect, Rgb(0, 0, 255)) > 0.1).then_some(())
            });

            park(&s);
            gone(&s, "task-preview");
            right_click(&s, &keys[0]);
            let all = wait_until("the task menu", PATIENCE, || {
                let layout = layout(&s);
                let items: Vec<Anchor> =
                    layout.anchors.iter().filter(|a| a.key.starts_with("menu:item:")).cloned().collect();
                (!items.is_empty()).then_some(items)
            });
            let labels: Vec<&str> = all.iter().filter_map(|a| a.label.as_deref()).collect();
            for wanted in ["New Window", "New Green Window", "Close all windows"] {
                assert!(labels.contains(&wanted), "{wanted:?} is not in {labels:?}");
            }
            let close = all.iter().find(|a| a.label.as_deref() == Some("Close all windows")).unwrap();
            let (x, y) = global(&s, close.rect);
            s.ctl().click(x, y);
            s.ipc().wait_no_window(|w| w.app_id == "fixture-app", PATIENCE);
            Ok(())
        }
    }

    /// The keys of the bar's tray cells.
    fn tray_keys(s: &Session) -> Vec<String> {
        layout(s)
            .anchors
            .iter()
            .filter(|a| a.key.starts_with("tray:"))
            .map(|a| a.key.clone())
            .collect()
    }

    /// The pixel at the centre of `rect`.
    fn centre_pixel(s: &Session, rect: LogicalRect) -> Rgb {
        let image = s.readback(
            OUTPUT,
            Some(LogicalRect::new(
                rect.x + rect.width / 2,
                rect.y + rect.height / 2,
                1,
                1,
            )),
        );
        image.pixel(0, 0)
    }

    scenario! {
        /// PN-13: a tray item with a red pixmap shows red in the bar; a left click hands it an
        /// activation token and then `Activate` at a point on the output; a right click opens its
        /// menu (`Open`, `More`, `Quit`, the mnemonic stripped), resting on `More` opens the
        /// submenu with its checked `Check`, `Open` sends `clicked`, and the item going away takes
        /// its cell away.
        fn pn_13_the_tray_shows_an_item_and_its_menu() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            wait_until("the tray watcher", PATIENCE, || {
                (s.panel_stats().helpers.panel.services.get("status-notifier-watcher").map(String::as_str)
                    == Some("owned"))
                .then_some(())
            });
            let mut item = FakeSniItem::start(
                s.bus_address(),
                SniOptions { icon: SniIcon::Pixmap([255, 0, 0]), ..SniOptions::default() },
            );
            item.wait_registrations(1);
            let keys = wait_until("the tray cell", PATIENCE, || {
                let keys = tray_keys(&s);
                (keys.len() == 1).then_some(keys)
            });
            let cell = anchor(&s, &keys[0]);
            park(&s);
            let colour = wait_until("the cell's red pixmap", PATIENCE, || {
                let colour = centre_pixel(&s, cell.rect);
                colour.near(Rgb(255, 0, 0), 24).then_some(colour)
            });
            assert!(colour.near(Rgb(255, 0, 0), 24), "{colour:?}");

            // A left click: the token first, then the activation at a point of the output.
            click(&s, &keys[0]);
            let token = item.wait_call("ProvideXdgActivationToken");
            assert!(token.split_whitespace().nth(1).is_some_and(|t| !t.is_empty()), "{token:?}");
            let activate = item.wait_call("Activate ");
            let calls = item.calls();
            let position = |prefix: &str| calls.iter().position(|call| call.starts_with(prefix));
            assert!(position("ProvideXdgActivationToken") < position("Activate "), "{calls:?}");
            let point: Vec<i32> = activate.split_whitespace().skip(1).map(|n| n.parse().expect("a number")).collect();
            assert!(
                point.len() == 2 && (0..1280).contains(&point[0]) && (0..720).contains(&point[1]),
                "{activate:?} is not on the output"
            );

            // A right click: the menu, its submenu on rest, the checkmark.
            right_click(&s, &keys[0]);
            let open = anchor(&s, "menu:item:1");
            assert_eq!(open.label.as_deref(), Some("Open"));
            let more = anchor(&s, "menu:item:3");
            assert_eq!(more.label.as_deref(), Some("More"));
            assert_eq!(anchor(&s, "menu:item:7").label.as_deref(), Some("Quit"));
            hover(&s, "menu:item:3");
            let check = anchor(&s, "menu:item:4");
            assert_eq!(check.label.as_deref(), Some("Check"));
            assert!(check.is("selected"), "the checkmark is not checked: {check:?}");
            hover(&s, "menu:item:1");
            click(&s, "menu:item:1");
            item.wait_call("Event 1 clicked");
            gone(&s, "menu:item:1");

            item.unregister();
            wait_until("the tray cell to go", PATIENCE, || tray_keys(&s).is_empty().then_some(()));
            Ok(())
        }
    }

    /// Waits until the panel helper reports `service` as `state` (`owned`, `ok`, …).
    fn wait_service(s: &Session, service: &str, state: &str) {
        wait_until(&format!("the panel helper's {service} to be {state}"), PATIENCE, || {
            (s.panel_stats().helpers.panel.services.get(service).map(String::as_str) == Some(state)).then_some(())
        });
    }

    /// A notification client on the session bus, once the helper is the notification server.
    fn notifier(s: &Session) -> NotifyClient {
        wait_service(s, "notifications", "owned");
        NotifyClient::connect(s.bus_address())
    }

    /// A hint as `Notify` takes it.
    fn hint<'a>(value: impl Into<Variant<'a>>) -> OwnedValue {
        OwnedValue::try_from(value.into()).expect("a hint value")
    }

    /// A notification with the actions `default` and hints, from the app `app`, that never times
    /// out by itself (`-1`: the server's reading time).
    fn send(client: &NotifyClient, app: &str, summary: &str, body: &str, hints: &[(&str, OwnedValue)]) -> u32 {
        let hints = hints
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        client.send(app, 0, "", summary, body, &["default", ""], hints, -1)
    }

    /// The toast anchors of the layout (`toast:<id>`, without the parts' suffixes).
    fn toasts(s: &Session) -> Vec<String> {
        layout(s).toasts.iter().filter_map(|toast| toast.kind.clone()).collect()
    }

    /// The share of the pixels of `rect` that are near `colour`.
    fn icon_share(s: &Session, rect: LogicalRect) -> f64 {
        share_of(s, rect, Rgb(0x20, 0xa0, 0xa0))
    }

    scenario! {
        /// PN-14: a notification from `fixture-app` shows as a toast at the bottom right, 5 px above
        /// the bar, with the app's icon, and goes after its reading time (4 s); a click on a
        /// toast sends the activation token and then invokes `default`, in that order.
        fn pn_14_a_notification_shows_as_a_toast() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            let client = notifier(&s);
            park(&s);
            let entry = [("desktop-entry", hint("fixture-app"))];
            let sent = std::time::Instant::now();
            let id = send(&client, "fixture", "Hello", "World", &entry);
            let key = format!("toast:{id}");
            let toast = anchor(&s, &key);
            let shown = sent.elapsed();
            let card = wait_until("the toast's card", PATIENCE, || {
                layout(&s).toasts.into_iter().find(|t| t.kind.as_deref() == Some(key.as_str()))
            });
            let bar = bar(&s);
            // The card settles (it slides in) at the bottom right, 5 px above the bar.
            let card = wait_until("the toast to settle", PATIENCE, || {
                let now = layout(&s).toasts.into_iter().find(|t| t.kind.as_deref() == Some(key.as_str()))?;
                (now.rect == card.rect || now.rect.y + now.rect.height == bar.y - 5).then_some(now)
            });
            assert_eq!(card.rect.y + card.rect.height, bar.y - 5, "{card:?} over {bar:?}");
            assert!(card.rect.x + card.rect.width <= 1280 && card.rect.x + card.rect.width >= 1280 - 40, "{card:?}");
            assert!(card.rect.x > 640, "{card:?}: not at the right");
            assert_eq!(toast.label.as_deref(), Some("Hello"));
            wait_until("the app's icon in the toast", PATIENCE, || (icon_share(&s, card.rect) > 0.001).then_some(()));
            wait_until("the toast to go", Duration::from_secs(8), || (!toasts(&s).contains(&key)).then_some(()));
            let lasted = sent.elapsed();
            assert!(
                lasted >= Duration::from_millis(3500) && lasted <= Duration::from_secs(6),
                "the toast showed after {shown:?} and went after {lasted:?}, not in 3.5…6 s"
            );

            // A click invokes the default action, after the activation token.
            let id = send(&client, "fixture", "Again", "Once more", &entry);
            click(&s, &format!("toast:{id}"));
            client.wait_signal(&format!("ActionInvoked {id} default"));
            let signals = client.signals();
            let position = |prefix: String| signals.iter().position(|signal| signal.starts_with(&prefix));
            let token = position(format!("ActivationToken {id} "));
            let invoked = position(format!("ActionInvoked {id} default"));
            assert!(token.is_some() && token < invoked, "{signals:?}");
            Ok(())
        }
    }

    scenario! {
        /// PN-15: a toast under the pointer stays past its reading time (6 s), and goes within its
        /// remaining time plus a second once the pointer leaves.
        fn pn_15_a_toast_under_the_pointer_stays() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            let client = notifier(&s);
            park(&s);
            let id = send(&client, "fixture", "Hold", "on", &[]);
            let key = format!("toast:{id}");
            hover(&s, &key);
            let since = std::time::Instant::now();
            while since.elapsed() < Duration::from_secs(6) {
                assert!(toasts(&s).contains(&key), "the toast went after {:?} under the pointer", since.elapsed());
                std::thread::sleep(Duration::from_millis(100));
            }
            park(&s);
            wait_until("the toast to go once released", Duration::from_secs(5), || {
                (!toasts(&s).contains(&key)).then_some(())
            });
            Ok(())
        }
    }

    scenario! {
        /// PN-16: with a fullscreen window a notification shows no toast; the bell counts it once
        /// the bar is back.
        fn pn_16_no_toast_over_a_fullscreen_window() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            let client = notifier(&s);
            anchor(&s, "notifications");
            let mut full = s.solid_window_with("full", [0, 160, 80], &["--fullscreen"]);
            s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible);
            wait_until("the bar to hide", PATIENCE, || layout(&s).bar.is_none().then_some(()));
            let id = send(&client, "fixture", "Quiet", "please", &[]);
            // Toasts would show within a moment: none does, in the whole time it takes to read one.
            let since = std::time::Instant::now();
            while since.elapsed() < Duration::from_millis(1500) {
                let now = layout(&s);
                assert!(now.toasts.is_empty() && !now.anchors.iter().any(|a| a.key.starts_with("toast:")), "{now:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
            full.terminate();
            s.ipc().wait_no_window(|w| w.app_id == "full", PATIENCE);
            let bell = anchor_where(&s, "notifications", "counting", |a| a.label.as_deref() == Some("1"));
            assert_eq!(bell.label.as_deref(), Some("1"), "notification {id}");
            assert!(toasts(&s).is_empty(), "a suppressed notification shows late");
            Ok(())
        }
    }

    scenario! {
        /// PN-17: the history entry's age reads `1m` a minute after the notification, `1h` after an
        /// hour and `1d` after a day.
        fn pn_17_the_history_shows_ages() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            let client = notifier(&s);
            park(&s);
            let id = send(&client, "fixture", "Old news", "", &[]);
            click(&s, "notifications");
            let age = format!("notification:{id}:age");
            anchor(&s, &age);
            for (offset_ms, wanted) in [(65_000, "1m"), (3_700_000, "1h"), (90_000_000, "1d")] {
                s.set_wall_clock(WallClockSet::offset(offset_ms));
                anchor_where(&s, &age, wanted, |a| a.label.as_deref() == Some(wanted));
            }
            Ok(())
        }
    }

    scenario! {
        /// PN-18: a right click on the bell turns Do Not Disturb on; then a normal notification
        /// shows no toast and a critical one does.
        fn pn_18_do_not_disturb_holds_back_normal_toasts() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            let client = notifier(&s);
            park(&s);
            assert!(!anchor(&s, "notifications").is("selected"));
            right_click(&s, "notifications");
            anchor_where(&s, "notifications", "on", |a| a.is("selected"));
            park(&s);
            let normal = send(&client, "fixture", "Normal", "", &[]);
            let critical = send(&client, "fixture", "Critical", "", &[("urgency", hint(2u8))]);
            let shown = format!("toast:{critical}");
            anchor(&s, &shown);
            assert!(!toasts(&s).contains(&format!("toast:{normal}")), "{:?}", toasts(&s));
            // The normal one is in the history all the same.
            assert_eq!(label(&s, "notifications"), "2");
            Ok(())
        }
    }

    /// The objects of the session's private PipeWire daemon (`pw-dump` with nothing of the
    /// user's environment).
    fn pipewire_objects(s: &Session) -> Vec<Value> {
        let mut command = std::process::Command::new("pw-dump");
        command
            .env_clear()
            .envs(s.pipewire().env())
            .env("PATH", "/usr/bin:/bin");
        let output = command.output().expect("cannot run pw-dump");
        assert!(
            output.status.success(),
            "pw-dump failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("pw-dump prints JSON")
    }

    /// The panel's id (`object.serial`) of the playback stream of the application `app`.
    fn stream_serial(s: &Session, app: &str) -> Option<u64> {
        pipewire_objects(s).iter().find_map(|object| {
            let props = &object["info"]["props"];
            (props["application.name"] == app && props["media.class"] == "Stream/Output/Audio")
                .then(|| props["object.serial"].as_u64())
                .flatten()
        })
    }

    /// The `channelVolumes` of the node whose `object.serial` is `serial`, or `None` while it has
    /// none.
    fn channel_volumes(s: &Session, serial: u64) -> Option<Vec<f64>> {
        let objects = pipewire_objects(s);
        let object = objects
            .iter()
            .find(|object| object["info"]["props"]["object.serial"] == serial)?;
        object["info"]["params"]["Props"]
            .as_array()?
            .iter()
            .find_map(|props| props["channelVolumes"].as_array())
            .map(|volumes| volumes.iter().filter_map(Value::as_f64).collect())
    }

    scenario! {
        /// PN-19: with a stream of the fixture app playing into Test Sink A, the mixer shows the
        /// output with its name and level and the stream's row with its output; dragging the stream's
        /// slider to its middle sets its channel volumes to 0.125 (the cubic of one half) on both
        /// channels; the app's task preview has the same stream's slider.
        fn pn_19_the_mixer_sets_a_streams_volume() -> Result<(), Skip> {
            gate()?;
            let s = builder().pipewire().start()?;
            s.require_ipc()?;
            // The window's app id is the stream's application name: the panel takes a native
            // client's pid from the socket's credentials (`pipewire.sec.pid`, this test process's,
            // not `application.process.id`), so the pid rule cannot match a stream played from the
            // test process and the name rule (03 §6.4.5, rule 3) does.
            let fixture = s.solid_window("fixture-audio", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "fixture-audio" && w.visible);
            let mut stream = TestStream::play(s.pipewire(), "fixture-audio", fixture.pid(), SINK_A);
            stream.node_id();
            stream.wait_linked();
            // The panel's ids are `object.serial`s, not the global ids the stream reports.
            let node = wait_until("the stream's serial", PATIENCE, || stream_serial(&s, "fixture-audio"));
            park(&s);

            click(&s, "mixer");
            let output = anchor(&s, "mixer:output");
            assert_eq!(output.label.as_deref(), Some("Test Sink A"), "{output:?}");
            let level = anchor(&s, "mixer:output:slider");
            assert!(level.label.as_deref().is_some_and(|l| l.ends_with('%')), "{level:?}");
            let key = format!("mixer:stream:{node}");
            let row = anchor(&s, &key);
            assert_eq!(row.label.as_deref(), Some("fixture-audio · Test Sink A"), "{row:?}");

            // Press on the left of the slider, drag to its middle, release: the volume is what
            // the middle stands for.
            let slider = anchor(&s, &format!("{key}:slider"));
            let (x, y) = global(&s, slider.rect);
            s.ctl().pointer_move(x - f64::from(slider.rect.width) / 4.0, y);
            s.ctl().pointer_button(BTN_LEFT, Press::Pressed);
            s.ctl().pointer_move(x, y);
            s.ctl().pointer_button(BTN_LEFT, Press::Released);
            let volumes = wait_until("the stream's volume", PATIENCE, || {
                let volumes = channel_volumes(&s, node)?;
                (volumes.len() == 2 && volumes.iter().all(|v| (v - 0.125).abs() < 0.01)).then_some(volumes)
            });
            assert_eq!(volumes.len(), 2, "{volumes:?}");

            // The task preview of the fixture app has the stream's slider too.
            s.ctl().tap("Escape");
            popup_gone(&s, "mixer");
            let cell = task_keys(&s).into_iter().next().expect("the fixture app's task cell");
            hover(&s, &cell);
            let preview = anchor(&s, &format!("task-preview:volume:{node}"));
            assert!(preview.label.as_deref().is_some_and(|l| l.ends_with('%')), "{preview:?}");
            Ok(())
        }
    }

    scenario! {
        /// PN-20: of two players the playing one comes first in the control centre and is selected;
        /// its play/pause and a seek click at the middle reach the player; the task preview of the
        /// app the other player belongs to shows that one's controls.
        fn pn_20_the_control_centre_controls_the_players() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            s.require_ipc()?;
            let _fixture = s.solid_window("fixture-app", [255, 0, 0]);
            s.wait_window(|w| w.app_id == "fixture-app" && w.visible);
            let quiet = FakeMpris::start(
                s.bus_address(),
                MprisOptions {
                    name: "a".into(),
                    identity: "Alpha".into(),
                    title: "Alpha Song".into(),
                    desktop_entry: "fixture-app".into(),
                    playing: false,
                    ..MprisOptions::default()
                },
            );
            let playing = FakeMpris::start(
                s.bus_address(),
                MprisOptions {
                    name: "b".into(),
                    identity: "Bravo".into(),
                    title: "Bravo Song".into(),
                    desktop_entry: String::new(),
                    playing: true,
                    ..MprisOptions::default()
                },
            );
            park(&s);
            click(&s, "control-centre");
            let first = anchor_where(&s, "control-centre:tab:0", "Bravo", |a| a.label.as_deref() == Some("Bravo"));
            assert!(first.is("selected"), "{first:?}");
            assert_eq!(anchor(&s, "control-centre:tab:1").label.as_deref(), Some("Alpha"));
            assert_eq!(label(&s, "control-centre:title"), "Bravo Song");

            click(&s, "control-centre:play-pause");
            playing.wait_call("PlayPause");
            assert!(!quiet.calls().iter().any(|call| call == "PlayPause"));

            let seek = anchor(&s, "control-centre:seek");
            click(&s, "control-centre:seek");
            let call = playing.wait_call("SetPosition");
            let parts: Vec<&str> = call.split_whitespace().collect();
            assert_eq!(parts[1], mpris::TRACK_ID, "{call:?}");
            let position: i64 = parts[2].parse().expect("a position");
            let length = MprisOptions::default().length_us;
            assert!((position - length / 2).abs() <= length / 20, "{call:?} is not the middle of {length} ({seek:?})");

            // The other player belongs to the fixture app: its preview has that player's controls.
            park(&s);
            s.ctl().tap("Escape");
            popup_gone(&s, "control-centre");
            let cell = task_keys(&s).into_iter().next().expect("the fixture app's task cell");
            hover(&s, &cell);
            let controls = wait_until("the player's controls in the task preview", PATIENCE, || {
                layout(&s).anchors.into_iter().find(|a| a.key.starts_with("task-preview:player:"))
            });
            assert_eq!(controls.label.as_deref(), Some("Alpha Song"), "{controls:?}");
            Ok(())
        }
    }

    scenario! {
        /// PN-21: the control centre shows the time and the date, the forecast's temperature from
        /// the fixture, and the four dials from the fake `/proc` and the fixed GPU reading.
        fn pn_21_the_control_centre_shows_time_weather_and_load() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            freeze_clock(&s);
            click(&s, "control-centre");
            assert_eq!(label(&s, "control-centre:clock"), "14:05");
            assert_eq!(label(&s, "control-centre:date"), "27th September 2026");
            let temperature = anchor(&s, "control-centre:weather:temperature");
            assert_eq!(temperature.label.as_deref(), Some("12°"), "{temperature:?}");
            // The first CPU sample after the watch starts has no reading; the second is 25 %.
            for (dial, wanted) in [("cpu", "25%"), ("ram", "25%"), ("gpu", "42%"), ("vram", "3%")] {
                let key = format!("control-centre:dial:{dial}");
                anchor_where(&s, &key, wanted, |a| a.label.as_deref() == Some(wanted));
            }
            Ok(())
        }
    }

    /// The number of entries the helper holds in its clipboard history.
    fn clipboard_entries(s: &Session) -> u64 {
        s.panel_stats()
            .helpers
            .panel
            .domains
            .get("clipboard")
            .map_or(0, |domain| domain.objects)
    }

    /// Holds a selection made of `types` (`--mime M --data TEXT | --file PATH` arguments) until it is
    /// replaced, and returns once the compositor took it.
    fn hold_selection(s: &Session, types: &[&str]) -> Client {
        let mut args = vec!["clip-set"];
        args.extend_from_slice(types);
        let holder = probes::spawn(s, &args);
        holder.wait_json(|line| line["event"] == "set");
        holder
    }

    scenario! {
        /// PN-23: the clipboard history takes a text, an image and a file list and leaves out what a
        /// password manager marked secret; `Super+C` (the default bind) opens the manager with its corner 12 px from
        /// the pointer, showing three entries, and choosing the text puts it on the selection.
        fn pn_23_the_clipboard_manager_lists_and_restores() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            wait_service(&s, "clipboard", "ok");
            let cover = skarn_e2e::dirs::fixtures().join("art").join("cover.png");
            let cover = cover.to_str().expect("a UTF-8 path");
            let folder = format!("file://{}\r\n", skarn_e2e::dirs::fixtures().join("art").display());
            let _alpha = hold_selection(&s, &["--mime", "text/plain;charset=utf-8", "--data", "alpha"]);
            wait_until("the text in the history", PATIENCE, || (clipboard_entries(&s) == 1).then_some(()));
            let _image = hold_selection(&s, &["--mime", "image/png", "--file", cover]);
            wait_until("the image in the history", PATIENCE, || (clipboard_entries(&s) == 2).then_some(()));
            let _files = hold_selection(&s, &["--mime", "text/uri-list", "--data", &folder]);
            wait_until("the file list in the history", PATIENCE, || (clipboard_entries(&s) == 3).then_some(()));
            let _secret = hold_selection(
                &s,
                &[
                    "--mime", "text/plain;charset=utf-8", "--data", "secret",
                    "--mime", "x-kde-passwordManagerHint", "--data", "secret",
                ],
            );
            // The secret never reaches the history: nothing more arrives while the manager could
            // have been told.
            let since = std::time::Instant::now();
            while since.elapsed() < Duration::from_secs(1) {
                assert_eq!(clipboard_entries(&s), 3, "the secret was recorded");
                std::thread::sleep(Duration::from_millis(100));
            }

            // Near the top of the output, so the popup opens below the pointer.
            s.ctl().pointer_move(300.0, 40.0);
            s.ctl().tap("Super+c");
            let popup = wait_until("the clipboard popup", PATIENCE, || {
                layout(&s).popup("clipboard").map(|popup| popup.rect)
            });
            assert_eq!((popup.x, popup.y), (312, 52), "{popup:?}");
            let entries = wait_until("three entries", PATIENCE, || {
                let entries: Vec<Anchor> =
                    layout(&s).anchors.into_iter().filter(|a| a.key.starts_with("clipboard:entry:")).collect();
                (entries.len() >= 3).then_some(entries)
            });
            let labels: Vec<&str> = entries.iter().filter_map(|a| a.label.as_deref()).collect();
            assert_eq!(entries.len(), 3, "{labels:?}");
            assert!(!labels.iter().any(|label| label.contains("secret")), "{labels:?}");
            let alpha = entries.iter().find(|a| a.label.as_deref() == Some("alpha")).expect("the text entry");
            let (x, y) = global(&s, alpha.rect);
            s.ctl().click(x, y);
            wait_clipboard_text(&s, "alpha");
            Ok(())
        }
    }

    /// The pixel in the middle of the output, where no bar and no window is (the picker's card is
    /// closed by then).
    fn output_centre(s: &Session) -> Rgb {
        s.readback(OUTPUT, Some(LogicalRect::new(640, 300, 1, 1))).pixel(0, 0)
    }

    /// Opens the wallpaper picker with its bind, chooses the green picture and waits until the
    /// picker is closed and the desktop is green (after the cross-fade).
    fn choose_green_wallpaper(s: &Session) {
        park(s);
        s.ctl().tap("Super+w");
        let entry = wait_until("the picker's green picture", PATIENCE, || {
            layout(s)
                .anchors
                .into_iter()
                .find(|a| a.key.starts_with("wallpaper:") && a.key.contains("green"))
        });
        let (x, y) = global(s, entry.rect);
        s.ctl().click(x, y);
        popup_gone(s, "wallpaper-picker");
        wait_until("the wallpaper to turn green", PATIENCE, || {
            let colour = output_centre(s);
            colour.near(Rgb(0, 255, 0), 8).then_some(colour)
        });
    }

    scenario! {
        /// PN-24: choosing the green picture in the wallpaper picker turns the output green after
        /// the cross-fade, and it is still green after Skarn restarts, with no action.
        fn pn_24_the_wallpaper_picker_sets_the_wallpaper() -> Result<(), Skip> {
            gate()?;
            let mut s = builder().start()?;
            choose_green_wallpaper(&s);
            s.restart_skarn();
            s.anchor(OUTPUT, "launcher");
            wait_until("the wallpaper to be green after the restart", PATIENCE, || {
                let colour = output_centre(&s);
                colour.near(Rgb(0, 255, 0), 8).then_some(colour)
            });
            Ok(())
        }
    }

    scenario! {
        /// PN-53: `volume` answers `unsupported` for `audio` while PipeWire is not there.
        fn pn_53_volume_needs_audio() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            s.require_ipc()?;
            let error = s.ipc().action(json!({"volume": "+5"})).expect_err("volume without PipeWire");
            match error {
                skarn_ipc::client::ClientError::Server(body) => {
                    assert_eq!(body.code, skarn_ipc::error::ErrorCode::Unsupported, "{body:?}");
                    assert_eq!(body.data, Some(json!({"feature": "audio"})), "{body:?}");
                }
                other => panic!("not a server error: {other:?}"),
            }
            Ok(())
        }
    }

    scenario! {
        /// PN-54: a client on the Background layer covers the panel's wallpaper, which is drawn
        /// below it.
        fn pn_54_a_background_client_covers_the_wallpaper() -> Result<(), Skip> {
            gate()?;
            let s = builder().start()?;
            choose_green_wallpaper(&s);
            let _cover = probes::spawn(
                &s,
                &["layer", "--output", OUTPUT, "--namespace", "pn54", "--colour", "c04020", "--background", "--fill"],
            );
            s.ipc().wait_for_layer(|l| l.namespace == "pn54", PATIENCE);
            wait_until("the client to cover the wallpaper", PATIENCE, || {
                let colour = output_centre(&s);
                colour.near(Rgb(0xc0, 0x40, 0x20), 8).then_some(colour)
            });
            Ok(())
        }
    }
}
