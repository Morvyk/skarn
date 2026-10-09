//! The panel's floating bar end to end (`docs/PANEL.md`, "The bar"): the default bar is a card
//! 8 px in from the sides and the bottom with the desktop around it, its zone is `height +
//! margin`, the gap takes no pointer, and `floating = false` is the docked strip.
//!
//! The session's output is `HEADLESS-1`, 3840×2160 at scale 1.5 (2560×1440 logical). The panel
//! sessions are docked unless a scenario asks for [`SessionBuilder::floating_bar`], so these are the
//! ones that read the product's default.

use skarn_e2e::testctl::PanelLayout;
use skarn_e2e::*;

const OUTPUT: &str = "HEADLESS-1";

/// The bar's height, the gap and the card's corner radius (the defaults).
const BAR: i32 = 46;
const MARGIN: i32 = 8;

/// An opaque bar over a known desktop, so the scenarios know what they read back.
const COLOURS: &str = r##"
[decorations]
panel_background = "#3060a0"
panel_border = "#00000000"
panel_desktop = "#182430"

[panel.wallpaper]
enable = false
"##;

const BAR_COLOUR: Rgb = Rgb(0x30, 0x60, 0xa0);
const DESKTOP: Rgb = Rgb(0x18, 0x24, 0x30);

fn output(s: &Session) -> Output {
    s.ipc()
        .outputs()
        .into_iter()
        .find(|output| output.name.as_str() == OUTPUT)
        .expect("the session has its output")
}

fn bar(s: &Session) -> LogicalRect {
    wait_until("the bar", PATIENCE, || s.panel_layout(OUTPUT).bar)
}

/// The widest run of the bar that no anchor covers, as (x, width) in logical pixels.
fn widest_gap(layout: &PanelLayout, bar: LogicalRect) -> (i32, i32) {
    let mut spans: Vec<(i32, i32)> = layout
        .anchors
        .iter()
        .map(|a| a.rect)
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

scenario! {
    /// FL-1: with no `[panel]` keys the bar floats: `panel-layout`'s bar is the card 8 px in from
    /// the sides and the bottom, a readback shows the bar's colour inside it and the desktop
    /// (within the shadow's reach) in the gap at its sides and under it.
    fn fl1_the_bar_floats_by_default() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().floating_bar().config(COLOURS).start()?;
        s.park_pointer();
        let rect = bar(&s);
        let logical = output(&s).logical;
        assert_eq!(
            (rect.x, rect.y, rect.width, rect.height),
            (MARGIN, logical.height - MARGIN - BAR, logical.width - 2 * MARGIN, BAR),
            "{rect:?}"
        );
        s.wait_idle();
        let layout = s.panel_layout(OUTPUT);
        let (x, width) = widest_gap(&layout, rect);
        assert!(width >= 40, "no free stretch in the bar: {layout:?}");
        let middle = x + width / 2;

        // Inside the card: the bar's colour (the corners are rounded: stay 20 px from them).
        let inside = s.readback(OUTPUT, Some(LogicalRect::new(middle, rect.y + 10, 8, BAR - 20)));
        for pixel in inside.pixels() {
            assert!(pixel.near(BAR_COLOUR, 3), "inside the card: {pixel:?}: {}", inside.describe());
        }
        // Under it, in the gap: the desktop, darkened at most by the shadow.
        let below = s.readback(OUTPUT, Some(LogicalRect::new(middle, logical.height - 3, 8, 3)));
        for pixel in below.pixels() {
            assert!(pixel.near(DESKTOP, 24) && !pixel.near(BAR_COLOUR, 6), "the gap below: {pixel:?}: {}", below.describe());
        }
        // At the sides.
        for x in [1, logical.width - 3] {
            let side = s.readback(OUTPUT, Some(LogicalRect::new(x, rect.y + 20, 2, 6)));
            for pixel in side.pixels() {
                assert!(pixel.near(DESKTOP, 24) && !pixel.near(BAR_COLOUR, 6), "the gap at the side: {pixel:?}");
            }
        }
        // The zone is the card and its gap.
        assert_eq!(output(&s).work_area.height, logical.height - BAR - MARGIN);
        Ok(())
    }
}

scenario! {
    /// FL-2: a click in the gap goes to what is below the panel: a window dragged down over the
    /// gap takes the focus from another one when it is clicked there, and a click inside the card
    /// at the same x does not.
    fn fl2_a_click_in_the_gap_reaches_the_window_below() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().floating_bar().config(COLOURS).start()?;
        let rect = bar(&s);
        let logical = output(&s).logical;
        let _low = s.solid_window_with("low", [200, 40, 40], &["--size", "600x300"]);
        let low = s.wait_window(|w| w.app_id == "low" && w.visible);
        // Its client area's bottom edge on the output's.
        s.ipc()
            .action(serde_json::json!({ "move-window": { "id": low.id, "x": 600, "y": logical.height - 300 } }))
            .expect("move-window failed");
        let low = s.wait_window(|w| w.app_id == "low" && w.geometry.y + w.geometry.height >= logical.height - 2);
        assert!(low.geometry.y + low.geometry.height > rect.y + rect.height, "{low:?} does not reach the gap");
        let _other = s.solid_window_with("other", [40, 200, 40], &["--size", "300x200"]);
        s.wait_window(|w| w.app_id == "other" && w.focused);
        let x = f64::from(low.geometry.x + 300);

        // In the card: the panel takes the click, the window stays unfocused.
        s.ctl().click(x, f64::from(rect.y + 5));
        s.wait_idle();
        assert!(!s.wait_window(|w| w.app_id == "low").focused, "a click in the card focused the window below");
        // In the gap: the window gets it.
        s.ctl().click(x, f64::from(logical.height - 3));
        s.wait_window(|w| w.app_id == "low" && w.focused);
        Ok(())
    }
}

scenario! {
    /// FL-3: `floating = false` is the old bar: the strip along the whole bottom edge, `work_area`
    /// 46 px shorter, the bar's colour down to the output's last row.
    fn fl3_docked_is_the_old_bar() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().config(COLOURS).config("[panel]\nfloating = false\n").start()?;
        s.park_pointer();
        let rect = bar(&s);
        let logical = output(&s).logical;
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (0, logical.height - BAR, logical.width, BAR), "{rect:?}");
        s.wait_idle();
        let layout = s.panel_layout(OUTPUT);
        let (x, width) = widest_gap(&layout, rect);
        let strip = s.readback(OUTPUT, Some(LogicalRect::new(x + width / 2, logical.height - 20, 8, 20)));
        for pixel in strip.pixels() {
            assert!(pixel.near(BAR_COLOUR, 3), "the strip: {pixel:?}: {}", strip.describe());
        }
        assert_eq!(output(&s).work_area.height, logical.height - BAR);
        Ok(())
    }
}

scenario! {
    /// FL-4: with `reactive_maximized = false` a maximised window ends above the bar and its gap (by default the bar goes flush, see panel_reactive.rs).
    fn fl4_a_maximised_window_stops_above_the_gap() -> Result<(), Skip> {
        gate()?;
        let s = SessionBuilder::new().panel().floating_bar().config("[panel]\nreactive_maximized = false\n").start()?;
        let logical = output(&s).logical;
        let _tall = s.solid_window_with("tall", [255, 0, 0], &["--maximized"]);
        let tall = s.wait_window(|w| w.app_id == "tall" && w.maximized && w.visible);
        assert_eq!(tall.frame.y + tall.frame.height, logical.height - BAR - MARGIN, "{tall:?}");
        let layout = s.panel_layout(OUTPUT);
        let rect = layout.bar.expect("the bar");
        assert!(tall.frame.y + tall.frame.height <= rect.y, "{tall:?} overlaps {rect:?}");
        Ok(())
    }
}
