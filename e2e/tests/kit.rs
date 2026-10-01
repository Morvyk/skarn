//! The panel's kit and host end to end (S2 02 §17.4, contract A14): K-1…K-5 and K-7 on a headless
//! Skarn with the panel on (`SessionBuilder::panel`, the real helpers on private buses). K-6 is
//! PN-51 (`e2e/tests/panel.rs`, with the native lock).
//!
//! The scenarios read the panel's places from `panel-layout` (anchors, the bar's rectangle, the
//! open popups), never from pixel positions they assume, and wait on state, never on sleeps,
//! except K-3's three seconds in which nothing may happen (HL-3's pattern). The session's output
//! is `HEADLESS-1`, 3840×2160 at scale 1.5 (2560×1440 logical), so the bar is 46 logical and 69
//! physical pixels tall.

use std::time::Duration;

use serde_json::json;
use skarn_e2e::testctl::{BTN_LEFT, PanelLayout};
use skarn_e2e::*;

/// The output of every scenario.
const OUTPUT: &str = "HEADLESS-1";

/// The bar's height in logical pixels (`[panel] height`, U2).
const BAR: i32 = 46;

/// The output's scale.
const SCALE: f64 = 1.5;

/// The panel's colours in K-1, set in `[decorations]` so the scenario knows what it blends: a
/// translucent blue bar (alpha 0xc0) with a faint white edge over a dark desktop.
const PANEL_COLOURS: &str = r##"
[decorations]
panel_background = "#3060a0c0"
panel_border = "#ffffff40"
panel_desktop = "#182430"

[panel.wallpaper]
enable = false
"##;

/// `panel_background`'s colour and alpha.
const BAR_COLOUR: (Rgb, u8) = (Rgb(0x30, 0x60, 0xa0), 0xc0);

/// 2026-09-27 12:34:59 UTC, in milliseconds.
const BEFORE_MINUTE_MS: i64 = 1_790_512_499_000;

/// `over` with alpha `alpha` blended over `under`, as the renderer blends into an sRGB target (in
/// its encoding).
fn blend(over: Rgb, alpha: u8, under: Rgb) -> Rgb {
    let a = f64::from(alpha) / 255.0;
    let mix = |o: u8, u: u8| (f64::from(o) * a + f64::from(u) * (1.0 - a)).round() as u8;
    Rgb(mix(over.0, under.0), mix(over.1, under.1), mix(over.2, under.2))
}

/// `r` in physical pixels of the output, grown by `by` on every side.
fn physical(r: LogicalRect, by: u32) -> (u32, u32, u32, u32) {
    let x0 = (f64::from(r.x) * SCALE).floor() as u32;
    let y0 = (f64::from(r.y) * SCALE).floor() as u32;
    let x1 = (f64::from(r.x + r.width) * SCALE).ceil() as u32;
    let y1 = (f64::from(r.y + r.height) * SCALE).ceil() as u32;
    (x0.saturating_sub(by), y0.saturating_sub(by), x1 + by, y1 + by)
}

/// The widest run of the bar that no anchor covers, as (x, width) in logical pixels.
fn widest_gap(layout: &PanelLayout, bar: LogicalRect) -> (i32, i32) {
    let mut spans: Vec<(i32, i32)> = layout
        .anchors
        .iter()
        .map(|anchor| anchor.rect)
        .filter(|r| r.y >= bar.y && r.y < bar.y + bar.height)
        .map(|r| (r.x, r.x + r.width))
        .collect();
    spans.sort();
    let mut best = (bar.x, 0);
    let mut from = bar.x;
    for (start, end) in spans.into_iter().chain([(bar.x + bar.width, bar.x + bar.width)]) {
        if start - from > best.1 {
            best = (from, start - from);
        }
        from = from.max(end);
    }
    best
}

/// Writes `[general] panel = on` into the session's config and reloads it over the IPC.
fn switch_panel(s: &Session, on: bool) {
    let path = s.config_path();
    let text = std::fs::read_to_string(path).expect("the session's config");
    let mut config: toml::Table = toml::from_str(&text).expect("the session's config is TOML");
    config["general"]
        .as_table_mut()
        .expect("the config has [general]")
        .insert("panel".into(), on.into());
    std::fs::write(path, toml::to_string(&config).expect("the config serialises")).expect("cannot write the config");
    s.ipc().action(json!("reload-config")).expect("reload-config failed");
}

/// The session's output as the IPC reports it.
fn output(s: &Session) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|output| output.name.as_str() == OUTPUT)
        .expect("the session has its output")
}

scenario! {
    /// K-1: a readback shows the bar: the bottom 69 physical rows (46 logical at 1.5) are the panel
    /// colour blended over the desktop within tolerance, below its 1 px edge, in a stretch of the
    /// bar no widget covers; the rows above them are the desktop.
    fn k1_the_bar_is_drawn_along_the_bottom() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().config(PANEL_COLOURS).start()?;
        s.park_pointer();
        let layout = wait_until("the bar", PATIENCE, || {
            let layout = s.panel_layout(OUTPUT);
            layout.bar.is_some().then_some(layout)
        });
        let bar = layout.bar.unwrap();
        let logical = output(&s).logical;
        assert_eq!((bar.x, bar.width, bar.height), (0, logical.width, BAR), "{bar:?}");
        assert_eq!(bar.y + bar.height, logical.height, "{bar:?}");
        s.wait_idle();

        // The middle half of the widest stretch of the bar without widgets, from 2 logical pixels
        // above the bar (3 physical rows of desktop) to the output's bottom edge.
        let (x, width) = widest_gap(&layout, bar);
        assert!(width >= 40, "no free stretch in the bar: {layout:?}");
        let image = s.readback(OUTPUT, Some(LogicalRect::new(x + width / 4, bar.y - 2, width / 2, BAR + 2)));
        assert_eq!(image.height, 72, "{}", image.describe());
        let desktop = image.pixel(image.width / 2, 0);
        let strip = blend(BAR_COLOUR.0, BAR_COLOUR.1, desktop);
        for y in 0..3 {
            for column in 0..image.width {
                let pixel = image.pixel(column, y);
                assert!(pixel.near(desktop, 1), "row {y} above the bar is {pixel:?}, not the desktop {desktop:?}");
                assert!(!pixel.near(strip, 3), "row {y} above the bar is the bar's colour");
            }
        }
        // Row 3 is the strip's edge; row 4 is half edge at 1.5. The other 67 of the 69 rows: the
        // strip over the desktop.
        assert!(!image.pixel(image.width / 2, 3).near(desktop, 3), "the strip does not start at row 3");
        for y in 5..image.height {
            for column in 0..image.width {
                let pixel = image.pixel(column, y);
                assert!(
                    pixel.near(strip, 3),
                    "row {y} of the bar is {pixel:?}, not {strip:?} ({:?} over {desktop:?}): {}",
                    BAR_COLOUR,
                    image.describe()
                );
            }
        }
        Ok(())
    }
}

scenario! {
    /// K-2: the IPC's `outputs` reports a `work_area` 46 px shorter with the panel on; a maximised
    /// window's height changes by 46 when the panel is switched off and on by config reloads.
    fn k2_the_bar_reserves_its_strip() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let logical = output(&s).logical;
        let area = wait_until("the bar's zone", PATIENCE, || {
            let area = output(&s).work_area;
            (area.height == logical.height - BAR).then_some(area)
        });
        assert_eq!((area.x, area.y, area.width), (logical.x, logical.y, logical.width), "{area:?}");

        let _tall = s.solid_window_with("tall", [255, 0, 0], &["--maximized"]);
        let tall = s.wait_window(|w| w.app_id == "tall" && w.maximized && w.visible);
        assert_eq!(tall.frame.y + tall.frame.height, area.y + area.height, "{tall:?} in {area:?}");
        let height = tall.geometry.height;

        switch_panel(&s, false);
        wait_until("the whole output as the work area", PATIENCE, || {
            (output(&s).work_area.height == logical.height).then_some(())
        });
        let grown = s.wait_window(|w| w.app_id == "tall" && w.geometry.height == height + BAR);
        assert!(grown.maximized, "{grown:?}");

        switch_panel(&s, true);
        wait_until("the bar's zone again", PATIENCE, || {
            (output(&s).work_area.height == logical.height - BAR).then_some(())
        });
        let shrunk = s.wait_window(|w| w.app_id == "tall" && w.geometry.height == height);
        assert!(shrunk.maximized, "{shrunk:?}");
        s.anchor(OUTPUT, "launcher");
        Ok(())
    }
}

scenario! {
    /// K-3: a fullscreen window hides the bar: `panel-layout` has no bar, a readback of the bar's
    /// strip shows the window, and the output renders nothing for 3 s while the panel's wall clock
    /// runs across a minute (no repaint of a fullscreen output for the clock).
    fn k3_a_fullscreen_window_hides_the_bar() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        s.anchor(OUTPUT, "clock");
        let _full = s.solid_window_with("full", [0, 160, 80], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible);
        wait_until("the bar to hide", PATIENCE, || s.panel_layout(OUTPUT).bar.is_none().then_some(()));
        s.park_pointer();
        s.wait_idle();
        let logical = output(&s).logical;
        let strip = s.readback(OUTPUT, Some(LogicalRect::new(0, logical.height - BAR, logical.width, BAR)));
        assert!(strip.all_near(Rgb(0, 160, 80), 0), "{}", strip.describe());

        // Two seconds before a minute, the clock running: its minute comes and goes unseen.
        s.set_wall_clock(WallClockSet::at(BEFORE_MINUTE_MS - 1_000));
        s.wait_idle();
        let before = s.ctl().frame_counters(OUTPUT);
        // The one sleep: "nothing happens for three seconds" has no event to wait for.
        std::thread::sleep(Duration::from_secs(3));
        let after = s.ctl().frame_counters(OUTPUT);
        assert_eq!(after, before, "a fullscreen output rendered for the panel's clock");
        assert!(s.panel_layout(OUTPUT).bar.is_none());
        Ok(())
    }
}

scenario! {
    /// K-4: the wall clock set to 12:34:59, then to 12:35:00: the clock's rectangle changes and
    /// nothing else on the output does.
    fn k4_a_minute_changes_the_clock_only() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        s.park_pointer();
        s.anchor(OUTPUT, "clock");
        s.set_wall_clock(WallClockSet::at(BEFORE_MINUTE_MS).frozen());
        s.wait_idle();
        let clock = s.anchor(OUTPUT, "clock");
        let before = s.readback(OUTPUT, None);
        s.set_wall_clock(WallClockSet::at(BEFORE_MINUTE_MS + 1_000).frozen());
        s.wait_idle();
        assert_eq!(s.anchor(OUTPUT, "clock"), clock, "the clock moved");
        let after = s.readback(OUTPUT, None);

        let (x0, y0, x1, y1) = physical(clock, 2);
        let inside = |x: u32, y: u32| x >= x0 && x < x1 && y >= y0 && y < y1;
        let outside = before.differences(&after, 0, inside);
        assert!(
            outside.is_empty(),
            "{} pixels changed outside the clock {clock:?}, the first {:?}",
            outside.len(),
            &outside[..outside.len().min(8)]
        );
        let changed = before.differences(&after, 0, |x, y| !inside(x, y));
        assert!(!changed.is_empty(), "the clock did not change from 12:34 to 12:35");
        Ok(())
    }
}

scenario! {
    /// K-5: a window under an open popup: a click on the window closes the popup and the window
    /// gets no button; the next click reaches it.
    fn k5_a_click_outside_a_popup_closes_it_and_is_swallowed() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().start()?;
        let window_client = s.solid_window("under", [40, 40, 200]);
        let window = s.wait_window(|w| w.app_id == "under" && w.visible);
        s.click_anchor(OUTPUT, "clock");
        let popup = wait_until("the calendar to open", PATIENCE, || {
            s.panel_layout(OUTPUT).popup("calendar").map(|popup| popup.rect)
        });
        let (ox, oy) = s.output_origin(OUTPUT);
        let (x, y) = (
            f64::from(window.geometry.x) + f64::from(window.geometry.width) / 2.0,
            f64::from(window.geometry.y) + f64::from(window.geometry.height) / 2.0,
        );
        let (lx, ly) = (x - ox, y - oy);
        assert!(
            !(lx >= f64::from(popup.x)
                && lx < f64::from(popup.x + popup.width)
                && ly >= f64::from(popup.y)
                && ly < f64::from(popup.y + popup.height)),
            "the window's middle is under the popup {popup:?}"
        );

        s.ctl().click(x, y);
        wait_until("the popup to close", PATIENCE, || {
            s.panel_layout(OUTPUT).popups.is_empty().then_some(())
        });
        // The next click reaches the window: its press and release are the only buttons it saw.
        s.ctl().click(x, y);
        window_client.wait_json(|line| line["event"] == "button" && line["state"] == "released");
        let buttons: Vec<Value> = window_client
            .json_lines()
            .into_iter()
            .filter(|line| line["event"] == "button")
            .collect();
        assert_eq!(buttons.len(), 2, "the window saw the click that closed the popup: {buttons:?}");
        assert!(buttons.iter().all(|line| line["button"] == BTN_LEFT), "{buttons:?}");
        assert_eq!(buttons[0]["state"], "pressed", "{buttons:?}");
        Ok(())
    }
}

scenario! {
    /// K-7: the kit and host under the Vulkan validation layer (with `SKARN_E2E_VALIDATION=1`,
    /// which the whole K set runs under too): the bar, a popup with its shadow opened and closed,
    /// a minute on the clock and a fullscreen window over the bar, with no validation error or
    /// hazard in Skarn's log. Without the variable there is nothing to validate and it passes.
    fn k7_the_panel_draws_without_validation_errors() -> Result<(), Skip> {
        gate()?;
        if std::env::var_os("SKARN_E2E_VALIDATION").is_none_or(|value| value != "1") {
            return Err(Skip("K-7 needs SKARN_E2E_VALIDATION=1".into()));
        }
        let s = SessionBuilder::new().panel().start()?;
        s.park_pointer();
        s.anchor(OUTPUT, "clock");
        s.set_wall_clock(WallClockSet::at(BEFORE_MINUTE_MS).frozen());
        s.wait_idle();
        s.set_wall_clock(WallClockSet::at(BEFORE_MINUTE_MS + 1_000).frozen());
        s.wait_idle();
        s.click_anchor(OUTPUT, "clock");
        wait_until("the calendar to open", PATIENCE, || s.panel_layout(OUTPUT).popup("calendar").map(|_| ()));
        s.wait_idle();
        s.ctl().tap("Escape");
        wait_until("the calendar to close", PATIENCE, || {
            s.panel_layout(OUTPUT).popups.is_empty().then_some(())
        });
        let _full = s.solid_window_with("full", [0, 160, 80], &["--fullscreen"]);
        s.wait_window(|w| w.app_id == "full" && w.fullscreen && w.visible);
        wait_until("the bar to hide", PATIENCE, || s.panel_layout(OUTPUT).bar.is_none().then_some(()));
        s.wait_idle();
        s.readback(OUTPUT, None);
        s.check_validation();
        Ok(())
    }
}
