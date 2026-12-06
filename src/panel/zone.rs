//! The bar's exclusive zone (02 §8.3, contract A22): the strip along the bar's edge of each
//! output that shows a bar (`[panel] position`: the bottom, the top, the left or the right) is
//! taken from the windows' work area, so a maximized window ends at the bar and a new one is
//! never placed under it.
//!
//! The strip is subtracted in [`Skarn::work_area`], the one place every placement, every fit and
//! the IPC's `outputs` ask, so there is nothing else to keep in step. Layer-shell clients are
//! still arranged by Smithay from the whole output (its `layer` module is crate-private): a
//! client bar anchored to the same edge is drawn over the panel's strip, and both zones are
//! taken from the windows. When the strip changes (the panel switched, its height, its edge or
//! `outputs` changed, an output added) the maximized windows are fitted again
//! ([`Skarn::refit_maximized`]), through the same comparison of the combined area the layers'
//! changes use (`LastZone`).
//!
//! The zone is the bar's strip of its *target* shape (a flat bar under a maximized window
//! reserves `height`, a floating one `height + margin`) and nothing at all while `[panel]
//! visibility` lets the bar hide (`autohide`, `dodge`: the bar overlays the windows).
//!
//! The zone keeps each output's strip as a thickness and an edge rather than a rectangle: the
//! strip is worked out from the output's current size when asked, so a mode or scale change
//! (which has no hook, L18) can never leave a stale strip behind; the arrange that follows it
//! re-fits the windows.

use std::collections::BTreeMap;

use smithay::output::Output;

use super::{
    config::PanelPosition,
    host::place::{beside_bar, edge_strip},
};
use crate::{
    state::Skarn,
    ui::kit::{rect, Rect},
};

/// The bar's strip per output (by name), empty while the panel is off, so that S1's work area
/// is what it was.
#[derive(Debug, Default)]
pub struct BarZone {
    /// What the bar reserves on each output that shows one: how thick (logical) and along which
    /// edge.
    strips: BTreeMap<String, (i32, PanelPosition)>,
}

impl BarZone {
    /// The bar's strip on `output` (output-local logical), or `None` when it shows no bar.
    pub fn strip(&self, output: &Output) -> Option<Rect> {
        let (reserved, edge) = *self.strips.get(&output.name())?;
        let (size, _) = crate::ui::output_logical(output)?;
        strip(size.w, size.h, reserved, edge)
    }

    /// How thick the bar's strip is on `output`, 0 when it shows no bar.
    pub fn reserved(&self, output: &str) -> i32 {
        self.strips.get(output).map_or(0, |(reserved, _)| *reserved)
    }

    /// Whether no output has a strip.
    pub fn is_empty(&self) -> bool {
        self.strips.is_empty()
    }

    /// Sets the bar's strip on `output`: `reserved` thick (0: no bar) along `edge`; whether that
    /// changed anything.
    fn set(&mut self, output: &str, reserved: i32, edge: PanelPosition) -> bool {
        let before = if reserved > 0 {
            self.strips.insert(output.to_owned(), (reserved, edge))
        } else {
            self.strips.remove(output)
        };
        match before {
            Some(before) => before != (reserved, edge),
            None => reserved > 0,
        }
    }
}

/// The strip of a bar that reserves `reserved` along `edge` of an output of `w` × `h` (logical):
/// its rows or columns along that edge, from end to end. Worked out by the host's own placement,
/// so the zone and the drawn strip can never disagree (02 §8.2).
fn strip(w: i32, h: i32, reserved: i32, edge: PanelPosition) -> Option<Rect> {
    let strip = edge_strip(edge, reserved, rect(0, 0, w, h));
    (!strip.size.is_empty()).then_some(strip)
}

/// The windows' area on an output at `output` (global logical): `layers`, the area the layer
/// surfaces' exclusive zones leave (global, S1's work area), less the bar's `strip`
/// (output-local) along its edge.
///
/// Should nothing be left (a bar as thick as the output), the layers' area stands: windows under
/// a bar are better than windows with no room at all, as S1 decided for the layers.
pub fn windows_area(output: Rect, layers: Rect, strip: Option<Rect>) -> Rect {
    let Some(strip) = strip.filter(|strip| !strip.size.is_empty()) else {
        return layers;
    };
    let beside = beside_bar(rect(0, 0, output.size.w, output.size.h), Some(strip));
    let beside = rect(
        output.loc.x + beside.loc.x,
        output.loc.y + beside.loc.y,
        beside.size.w,
        beside.size.h,
    );
    match layers.intersection(beside) {
        Some(area) if !area.size.is_empty() => area,
        _ => layers,
    }
}

impl Skarn {
    /// Brings the zone up to date with the panel: a strip of the theme's bar along its edge on every
    /// output `[panel] outputs` names while the panel is on, none otherwise, and the maximized
    /// windows of the outputs whose strip changed fitted again. Called where the host opens and
    /// closes its bars; cheap and without effect when nothing changed, and returns at once while
    /// the panel is off and the zone empty.
    pub fn panel_zone_sync(&mut self) {
        if !self.panel.enabled && self.panel.zone.is_empty() {
            return;
        }
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let names: Vec<String> = outputs.iter().map(Output::name).collect();
        // Outputs that went away take their strip with them.
        self.panel.zone.strips.retain(|name, _| names.contains(name));
        let shape = self.panel.theme.bar_shape();
        let mut moved = Vec::new();
        for (output, name) in outputs.iter().zip(&names) {
            let shows = self.panel.enabled && self.panel.config.outputs.includes(name);
            // What the windows lose follows the bar's *targets* (flat or floating, able to hide
            // or not), never the animation between them: `crate::panel::react`.
            let reserved = if shows {
                crate::panel::react::zone_reserved(
                    shape,
                    self.panel.config.visibility,
                    self.panel.host.bar_flat_target(name),
                )
            } else {
                0
            };
            if self.panel.zone.set(name, reserved, shape.edge) {
                moved.push(output);
            }
        }
        for output in moved {
            self.refit_if_moved(output, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2560 × 1440 output right of a 1920 px wide one.
    fn output() -> Rect {
        rect(1920, 0, 2560, 1440)
    }

    /// The strip of a bar along the bottom, as most of these tests have it.
    fn strip(w: i32, h: i32, reserved: i32) -> Option<Rect> {
        super::strip(w, h, reserved, PanelPosition::Bottom)
    }

    #[test]
    fn the_strip_is_the_bottom_rows_of_the_output() {
        assert_eq!(strip(2560, 1440, 46), Some(rect(0, 1394, 2560, 46)));
        // Never more than the output.
        assert_eq!(strip(800, 30, 46), Some(rect(0, 0, 800, 30)));
        assert_eq!(strip(800, 600, 0), None);
    }

    #[test]
    fn the_strip_of_each_edge_is_taken_from_that_side_of_the_windows() {
        let on = |edge| super::strip(2560, 1440, 46, edge);
        assert_eq!(on(PanelPosition::Top), Some(rect(0, 0, 2560, 46)));
        assert_eq!(on(PanelPosition::Left), Some(rect(0, 0, 46, 1440)));
        assert_eq!(on(PanelPosition::Right), Some(rect(2514, 0, 46, 1440)));
        // No client bar: the output less the strip, wherever the output is.
        let area = |edge| windows_area(output(), output(), on(edge));
        assert_eq!(area(PanelPosition::Bottom), rect(1920, 0, 2560, 1394));
        assert_eq!(area(PanelPosition::Top), rect(1920, 46, 2560, 1394));
        assert_eq!(area(PanelPosition::Left), rect(1920 + 46, 0, 2514, 1440));
        assert_eq!(area(PanelPosition::Right), rect(1920, 0, 2514, 1440));
        // A client bar at the top and the panel's on the left: both are taken.
        let top = rect(1920, 40, 2560, 1400);
        assert_eq!(
            windows_area(output(), top, on(PanelPosition::Left)),
            rect(1966, 40, 2514, 1400)
        );
        // A client bar on the same edge, lower than the panel's: it sits on the strip.
        let low = rect(1920, 30, 2560, 1410);
        assert_eq!(
            windows_area(output(), low, on(PanelPosition::Top)),
            rect(1920, 46, 2560, 1394)
        );
        // A column as wide as the output leaves the layers' area.
        let whole = super::strip(2560, 1440, 4000, PanelPosition::Right);
        assert_eq!(windows_area(output(), output(), whole), output());
    }

    #[test]
    fn without_a_bar_the_work_area_is_s1_s() {
        let layers = rect(1920, 40, 2560, 1400);
        assert_eq!(windows_area(output(), layers, None), layers);
        assert_eq!(windows_area(output(), layers, Some(rect(0, 1440, 2560, 0))), layers);
    }

    #[test]
    fn the_bar_s_strip_is_taken_from_the_windows() {
        let strip = strip(2560, 1440, 46);
        // No client bar: the output less the strip.
        assert_eq!(windows_area(output(), output(), strip), rect(1920, 0, 2560, 1394));
        // A client bar at the top: both are taken.
        let top = rect(1920, 40, 2560, 1400);
        assert_eq!(windows_area(output(), top, strip), rect(1920, 40, 2560, 1354));
        // A client bar at the bottom, lower than the panel's: it sits on the strip (A22), so the
        // strip is all that is taken.
        let low = rect(1920, 0, 2560, 1410);
        assert_eq!(windows_area(output(), low, strip), rect(1920, 0, 2560, 1394));
        // A higher one at the bottom takes more than the strip; so does a dock on the left.
        let high = rect(1920, 0, 2560, 1360);
        assert_eq!(windows_area(output(), high, strip), high);
        let left = rect(1984, 0, 2496, 1440);
        assert_eq!(windows_area(output(), left, strip), rect(1984, 0, 2496, 1394));
    }

    #[test]
    fn a_bar_that_leaves_nothing_leaves_the_layers_area() {
        let whole = strip(2560, 1440, 2000);
        assert_eq!(windows_area(output(), output(), whole), output());
        // A client zone wholly inside the strip's rows: nothing is left above the strip.
        let inside = rect(1920, 1400, 2560, 40);
        assert_eq!(windows_area(output(), inside, strip(2560, 1440, 46)), inside);
    }

    #[test]
    fn setting_a_strip_says_whether_it_changed() {
        let bottom = PanelPosition::Bottom;
        let mut zone = BarZone::default();
        assert!(!zone.set("A", 0, bottom));
        assert!(zone.set("A", 46, bottom));
        assert!(!zone.set("A", 46, bottom));
        assert_eq!(zone.reserved("A"), 46);
        assert!(zone.set("A", 60, bottom));
        // Another edge is another strip, as thick or not.
        assert!(zone.set("A", 60, PanelPosition::Left));
        assert!(!zone.set("A", 60, PanelPosition::Left));
        assert!(zone.set("A", 0, PanelPosition::Left));
        assert!(zone.is_empty());
        assert_eq!(zone.reserved("A"), 0);
        assert!(!zone.set("A", 0, bottom));
    }

    /*
     * The whole compositor, without a GPU
     */

    use crate::{config::Config, input::seat_tests::Harness, panel::config::PanelOutputs};

    /// Switches the panel of `harness` from `old` to `new`, as a reload does.
    fn apply(harness: &mut Harness, old: &Config, new: &Config) {
        harness.state.apply_panel_config(old, new);
        harness.dispatch();
    }

    /// `config` with the panel on (or off), the bar docked: the strip is its 46 px.
    fn panel(on: bool, config: &Config) -> Config {
        let mut config = config.clone();
        config.general.panel = on;
        config.panel.floating = false;
        config
    }

    /// The height the maximized `window` was last asked to have.
    fn asked_height(window: &smithay::desktop::Window) -> i32 {
        let toplevel = window.toplevel().expect("a Wayland window");
        toplevel.with_pending_state(|state| state.size).expect("a size").h
    }

    #[test]
    fn the_work_area_and_maximized_windows_follow_the_panel() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let mut app = harness.connect();
        let toplevel = app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.maximize_window(&window);
        // The client acknowledges it and commits: only then is the window maximized.
        app.sync(&mut harness);
        toplevel.surface.commit();
        app.sync(&mut harness);
        let whole = harness.state.work_area(&output).unwrap();
        assert_eq!(whole, rect(0, 0, 1280, 720));
        let tall = asked_height(&window);

        // On: the bar's 46 px are taken, from the work area and the maximized window.
        let off = Config::without_panel();
        let on = panel(true, &off);
        apply(&mut harness, &off, &on);
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 46);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 674)));
        assert_eq!(asked_height(&window), tall - 46);

        // A taller bar takes more.
        let mut higher = on.clone();
        higher.panel.height = 60;
        apply(&mut harness, &on, &higher);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 660)));
        assert_eq!(asked_height(&window), tall - 60);

        // An output `[panel] outputs` does not name shows no bar and keeps its whole area.
        let mut elsewhere = higher.clone();
        elsewhere.panel.outputs = PanelOutputs::Only(vec!["OUT-2".into()]);
        apply(&mut harness, &higher, &elsewhere);
        assert_eq!(harness.state.work_area(&output), Some(whole));
        assert_eq!(asked_height(&window), tall);
        // Until it is added, when it gets the strip.
        let second = harness.add_output("OUT-2", (800, 600), (1280, 0));
        assert_eq!(harness.state.work_area(&second), Some(rect(1280, 0, 800, 540)));
        apply(&mut harness, &elsewhere, &higher);

        // Off: S1's work area again, and the window gets its height back.
        apply(&mut harness, &higher, &off);
        assert!(harness.state.panel.zone.is_empty());
        assert_eq!(harness.state.work_area(&output), Some(whole));
        assert_eq!(harness.state.work_area(&second), Some(rect(1280, 0, 800, 600)));
        assert_eq!(asked_height(&window), tall);
    }

    #[test]
    fn a_floating_bar_reserves_its_gap_and_the_windows_follow_every_key() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let off = Config::without_panel();
        // The default is floating: the 46 px card and the 8 px gap under it are the zone.
        let mut on = off.clone();
        on.general.panel = true;
        assert!(on.panel.floating);
        apply(&mut harness, &off, &on);
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 54);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 666)));

        // A wider gap takes more, and so does a taller bar; the radius moves nothing.
        let mut wider = on.clone();
        wider.panel.margin = 20;
        apply(&mut harness, &on, &wider);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 654)));
        let mut round = wider.clone();
        round.panel.radius = Some(4);
        apply(&mut harness, &wider, &round);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 654)));
        let mut taller = round.clone();
        taller.panel.height = 60;
        apply(&mut harness, &round, &taller);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 640)));

        // Docked again, the margin does nothing: the strip is the bar's height.
        let mut docked = taller.clone();
        docked.panel.floating = false;
        apply(&mut harness, &taller, &docked);
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 60);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 660)));
        // A zero margin, floating, takes the bar's height alone.
        let mut flush = taller.clone();
        flush.panel.margin = 0;
        apply(&mut harness, &docked, &flush);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 660)));
    }

    /// A fullscreen window has its whole output, whatever the panel takes from the windows, and
    /// also when it was maximized before it went fullscreen: it is still maximized then, as it
    /// will be again when it leaves, and the maximized windows are fitted to the work area
    /// whenever that changes. (Fitted with them, it stood above the bar until it was made
    /// fullscreen anew.)
    #[test]
    fn a_fullscreen_window_keeps_its_output_when_the_work_area_changes() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let mut app = harness.connect();
        let toplevel = app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        let mut settle = |harness: &mut Harness| {
            app.sync(harness);
            toplevel.surface.commit();
            app.sync(harness);
        };
        let asked = |window: &smithay::desktop::Window| {
            let toplevel = window.toplevel().expect("a Wayland window");
            let size = toplevel.with_pending_state(|state| state.size).expect("a size");
            (size.w, size.h)
        };
        harness.state.maximize_window(&window);
        settle(&mut harness);
        let (wide, tall) = asked(&window);
        harness.state.fullscreen_window_request(&window, None);
        settle(&mut harness);
        assert!(crate::window::is_fullscreen(&window) && crate::window::is_maximized(&window));
        let place = |harness: &Harness| harness.state.space.element_location(&window).map(|at| (at.x, at.y));
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));

        // The panel comes, and grows: the work area shrinks under the window, which stays.
        let off = Config::without_panel();
        let on = panel(true, &off);
        apply(&mut harness, &off, &on);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 674)));
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));
        let mut higher = on.clone();
        higher.panel.height = 60;
        apply(&mut harness, &on, &higher);
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));
        // So it does when every maximized window is fitted again for another reason.
        harness.state.refit_maximized(&output);
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));

        // Out of fullscreen it is maximized in the work area as it is now, not as it was.
        harness.state.unfullscreen_window(&window);
        settle(&mut harness);
        assert!(crate::window::is_maximized(&window) && !crate::window::is_fullscreen(&window));
        assert_eq!(asked(&window), (wide, tall - 60));
        // And from maximized it returns to what it was before either.
        harness.state.unmaximize_window(&window);
        settle(&mut harness);
        assert_eq!(asked(&window), (400, 300));

        // A game asks for both, in either order: fullscreen first, the window is told that it
        // is maximized and keeps its output; no longer maximized, it still does, and leaves
        // fullscreen as the window it was.
        harness.state.fullscreen_window_request(&window, None);
        settle(&mut harness);
        harness.state.maximize_window(&window);
        settle(&mut harness);
        assert!(crate::window::is_fullscreen(&window) && crate::window::is_maximized(&window));
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));
        harness.state.unmaximize_window(&window);
        settle(&mut harness);
        assert!(crate::window::is_fullscreen(&window) && !crate::window::is_maximized(&window));
        assert_eq!((asked(&window), place(&harness)), ((1280, 720), Some((0, 0))));
        harness.state.unfullscreen_window(&window);
        settle(&mut harness);
        assert_eq!(asked(&window), (400, 300));
    }

    #[test]
    fn the_work_area_follows_the_bar_s_edge() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let mut app = harness.connect();
        let toplevel = app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.maximize_window(&window);
        app.sync(&mut harness);
        toplevel.surface.commit();
        app.sync(&mut harness);
        let off = Config::without_panel();
        let mut last = off.clone();
        let asked = |window: &smithay::desktop::Window| {
            let toplevel = window.toplevel().expect("a Wayland window");
            let size = toplevel.with_pending_state(|state| state.size).expect("a size");
            (size.w, size.h)
        };
        // Docked, 46 px thick: each edge takes its rows or columns, and the maximized window
        // is fitted to what is left.
        for (position, area) in [
            (PanelPosition::Bottom, rect(0, 0, 1280, 674)),
            (PanelPosition::Top, rect(0, 46, 1280, 674)),
            (PanelPosition::Left, rect(46, 0, 1234, 720)),
            (PanelPosition::Right, rect(0, 0, 1234, 720)),
        ] {
            let mut on = panel(true, &off);
            on.panel.position = position;
            apply(&mut harness, &last, &on);
            assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 46, "{position:?}");
            assert_eq!(harness.state.work_area(&output), Some(area), "{position:?}");
            let frame = harness.state.window_frame(&window).map(|(frame, _)| frame);
            if let Some(frame) = frame {
                assert!(area.contains_rect(frame), "{position:?}: {frame:?} in {area:?}");
            }
            let (w, h) = asked(&window);
            assert!(w <= area.size.w && h <= area.size.h, "{position:?}: {w} x {h}");
            last = on;
        }
        // Floating on the left: the card's 46 px and the 8 px gap.
        let mut floating = last.clone();
        floating.panel.floating = true;
        floating.panel.position = PanelPosition::Left;
        apply(&mut harness, &last, &floating);
        // The maximized window flattens the bar (`reactive_maximized`): 46 px again.
        assert!(matches!(harness.state.panel.zone.reserved("OUT-1"), 46 | 54));
        apply(&mut harness, &floating, &off);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 720)));
    }

    #[test]
    fn a_gone_output_takes_its_strip_with_it() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("OUT-1", (1280, 720), (0, 0));
        let second = harness.add_output("OUT-2", (800, 600), (1280, 0));
        let off = Config::without_panel();
        apply(&mut harness, &off, &panel(true, &off));
        assert_eq!(harness.state.panel.zone.reserved("OUT-2"), 46);
        harness.state.space.unmap_output(&second);
        harness.state.on_output_removed(&second);
        harness.state.panel_zone_sync();
        assert_eq!(harness.state.panel.zone.reserved("OUT-2"), 0);
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 46);
    }
}
