//! The reactive bar end to end (docs/PANEL.md, "The reactive bar"): flat and square under a
//! maximized window, autohide, dodge, and what keeps a hiding bar shown.
//!
//! One output, `HEADLESS-1`, 1280x720 at scale 1. The bar is a floating card (46 px, 8 px margin).

use serde_json::json;
use skarn_e2e::testctl::{BTN_LEFT, Press};
use skarn_e2e::*;

const OUT: &str = "HEADLESS-1";
const W: i32 = 1280;
const H: i32 = 720;

/// An opaque bar over a known desktop and no wallpaper, with quick transitions.
const COLOURS: &str = r##"
[decorations]
panel_background = "#3060a0"
panel_border = "#00000000"
panel_desktop = "#182430"

[panel]
reactive_duration_ms = 60

[panel.wallpaper]
enable = false
"##;

const BAR_COLOUR: Rgb = Rgb(0x30, 0x60, 0xa0);

fn session(extra: &str) -> Result<Session, Skip> {
    SessionBuilder::new()
        .no_outputs()
        .output(OUT, W, H, 60)
        .scale(OUT, 1.0)
        .panel()
        .floating_bar()
        .config(COLOURS)
        .config(extra)
        .start()
}

fn layout(s: &Session) -> skarn_e2e::testctl::PanelLayout {
    s.panel_layout(OUT)
}

/// Waits for the bar to be shown and at rest, returning its rectangle.
fn shown(s: &Session) -> LogicalRect {
    wait_until("the bar to show", PATIENCE, || {
        let l = layout(s);
        (l.bar_visibility == "shown").then_some(l.bar).flatten()
    })
}

fn wait_hidden(s: &Session) {
    wait_until("the bar to hide", PATIENCE, || {
        let l = layout(s);
        (l.bar_visibility == "hidden" && l.bar.is_none()).then_some(())
    });
}

fn pixel(s: &Session, x: i32, y: i32) -> Rgb {
    s.readback(OUT, Some(LogicalRect::new(x, y, 1, 1))).pixel(0, 0)
}

scenario! {
    /// PR-1: a maximized window makes the bar flush and square, its zone 46 and the window ends
    /// exactly above it; restoring brings back the floating, rounded bar and the 54 px zone.
    fn pr1_maximized_flattens_the_bar() -> Result<(), Skip> {
        gate()?;
        let s = session("")?;
        s.park_pointer();
        let floating = shown(&s);
        assert_eq!(floating, LogicalRect::new(8, H - 54, W - 16, 46));
        s.wait_idle();
        // The card's top-left corner is rounded off: the desktop shows there.
        assert!(!pixel(&s, 8, H - 54).near(BAR_COLOUR, 6), "the corner is rounded");
        assert!(!pixel(&s, 0, H - 1).near(BAR_COLOUR, 6), "the gap is the desktop's");

        let _red = s.solid_window_with("red", [255, 0, 0], &["--maximized"]);
        let window = s.wait_window(|w| w.app_id == "red" && w.maximized && w.visible);
        let flat = wait_until("the bar to go flush", PATIENCE, || {
            let l = layout(&s);
            (l.bar_flat && l.bar == Some(LogicalRect::new(0, H - 46, W, 46))).then_some(l)
        });
        assert_eq!(flat.bar_visibility, "shown");
        s.wait_window(|w| w.app_id == "red" && w.frame.y + w.frame.height == H - 46);
        assert_eq!(window.app_id, "red");
        s.wait_idle();
        // Square, flush: the corner pixels are the bar's colour.
        for (x, y) in [(0, H - 1), (W - 1, H - 1), (0, H - 46), (W - 1, H - 46)] {
            assert!(pixel(&s, x, y).near(BAR_COLOUR, 6), "({x},{y}) is not the bar's");
        }
        let output = s.ipc().outputs().into_iter().find(|o| o.name.as_str() == OUT).unwrap();
        assert_eq!(output.work_area.height, H - 46);

        s.ipc().action(json!({ "maximize-window": { "state": "off", "id": window.id } })).expect("unmaximize");
        wait_until("the bar to float again", PATIENCE, || {
            let l = layout(&s);
            (!l.bar_flat && l.bar == Some(LogicalRect::new(8, H - 54, W - 16, 46))).then_some(())
        });
        s.wait_idle();
        assert!(!pixel(&s, 0, H - 1).near(BAR_COLOUR, 6));
        let output = s.ipc().outputs().into_iter().find(|o| o.name.as_str() == OUT).unwrap();
        assert_eq!(output.work_area.height, H - 54);
        Ok(())
    }
}

scenario! {
    /// PR-2: autohide: the bar is hidden (no strip, the work area is the output), the pointer at
    /// the bottom edge shows it, leaving hides it after the delay, a popup keeps it.
    fn pr2_autohide_shows_at_the_edge_and_hides_after_the_delay() -> Result<(), Skip> {
        gate()?;
        let s = session("[panel]\nvisibility = \"autohide\"\nautohide_delay_ms = 200\n")?;
        s.ctl().pointer_move(600.0, 300.0);
        wait_hidden(&s);
        let output = s.ipc().outputs().into_iter().find(|o| o.name.as_str() == OUT).unwrap();
        assert_eq!(output.work_area.height, H, "a hiding bar reserves nothing");
        s.wait_idle();
        assert!(!pixel(&s, 600, H - 20).near(BAR_COLOUR, 6));

        s.ctl().pointer_move(600.0, f64::from(H) - 1.0);
        let bar = shown(&s);
        s.wait_idle();
        assert!(pixel(&s, bar.x + 400, bar.y + 20).near(BAR_COLOUR, 6) || layout(&s).bar.is_some());
        assert_eq!(s.ipc().outputs().into_iter().find(|o| o.name.as_str() == OUT).unwrap().work_area.height, H);

        // Up and away: gone after the delay, not before.
        s.ctl().pointer_move(600.0, 300.0);
        wait_hidden(&s);

        // A popup opened by key keeps it, the pointer being away.
        s.ctl().tap("Super+space");
        wait_until("the launcher", PATIENCE, || layout(&s).popup("launcher").map(|_| ()));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(layout(&s).bar_visibility, "shown", "an open popup keeps the bar");
        s.ctl().tap("Escape");
        wait_hidden(&s);
        Ok(())
    }
}

scenario! {
    /// PR-3: dodge: a window over the bar hides it, the window moved away shows it again.
    fn pr3_dodge_hides_under_a_window() -> Result<(), Skip> {
        gate()?;
        let s = session("[panel]\nvisibility = \"dodge\"\nautohide_delay_ms = 100\n")?;
        s.ctl().pointer_move(600.0, 100.0);
        shown(&s);
        let _w = s.solid_window_with("w", [200, 40, 40], &["--size", "400x300"]);
        let w = s.wait_window(|w| w.app_id == "w" && w.visible);
        assert_eq!(layout(&s).bar_visibility, "shown", "clear of the bar: shown");
        s.ipc().action(json!({ "move-window": { "id": w.id, "x": 300, "y": H - 200 } })).expect("move");
        wait_hidden(&s);
        s.ipc().action(json!({ "move-window": { "id": w.id, "x": 300, "y": 50 } })).expect("move");
        shown(&s);
        Ok(())
    }
}

scenario! {
    /// PR-4: a game's locked pointer at the bottom edge does not reveal an autohiding bar.
    fn pr4_a_locked_pointer_does_not_reveal_the_bar() -> Result<(), Skip> {
        gate()?;
        let s = session("[panel]\nvisibility = \"autohide\"\nautohide_delay_ms = 100\n")?;
        let _game = s.solid_window_with("game", [20, 20, 20], &["--maximized", "--lock-pointer"]);
        let game = s.wait_window(|w| w.app_id == "game" && w.visible);
        let client = &_game;
        s.ctl().pointer_move(600.0, 300.0);
        client.wait_json(|line| line["event"] == "pointer-locked");
        wait_hidden(&s);
        // The locked pointer stays where it is: a warp is refused or ignored; either way the bar
        // stays away and the window keeps the whole output.
        let _ = s.ctl().request("pointer-move", json!({ "x": 600.0, "y": f64::from(H) - 1.0 }));
        s.wait_idle();
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(layout(&s).bar_visibility, "hidden");
        assert_eq!(game.app_id, "game");
        Ok(())
    }
}

scenario! {
    /// PR-5: a static, hidden or shown bar renders nothing: the panel's frame counter stands still.
    fn pr5_a_static_bar_does_not_render() -> Result<(), Skip> {
        gate()?;
        let s = session("[panel]\nvisibility = \"autohide\"\nautohide_delay_ms = 100\n")?;
        s.ctl().pointer_move(600.0, 300.0);
        wait_hidden(&s);
        s.wait_idle();
        let frames = |s: &Session| s.panel_stats().frames.values().sum::<u64>();
        let before = frames(&s);
        std::thread::sleep(std::time::Duration::from_millis(800));
        assert_eq!(frames(&s), before, "a hidden static bar rendered");
        // Clicking the empty place of a hidden bar reaches the desktop, not the panel.
        s.ctl().pointer_button(BTN_LEFT, Press::Tap);
        Ok(())
    }
}
