//! The bar's exclusive zone (02 §8.3, contract A22): the strip along the bottom of each output
//! that shows a bar is taken from the windows' work area, so a maximized window ends above the
//! bar and a new one is never placed under it.
//!
//! The strip is subtracted in [`Skarn::work_area`], the one place every placement, every fit and
//! the IPC's `outputs` ask, so there is nothing else to keep in step. Layer-shell clients are
//! still arranged by Smithay from the whole output (its `layer` module is crate-private): a
//! client bar anchored to the bottom is drawn over the panel's strip, and both zones are taken
//! from the windows. When the strip changes (the panel switched, its height or `outputs`
//! changed, an output added) the maximized windows are fitted again ([`Skarn::refit_maximized`]),
//! through the same comparison of the combined area the layers' changes use (`LastZone`).
//!
//! The zone is the bar's strip of its *target* shape (a flat bar under a maximized window
//! reserves `height`, a floating one `height + margin`) and nothing at all while `[panel]
//! visibility` lets the bar hide (`autohide`, `dodge`: the bar overlays the windows).
//!
//! The zone keeps each output's bar height rather than its rectangle: the strip is worked out
//! from the output's current size when asked, so a mode or scale change (which has no hook,
//! L18) can never leave a stale strip behind; the arrange that follows it re-fits the windows.

use std::collections::BTreeMap;

use smithay::output::Output;

use super::host::place::{place, Place};
use crate::{
    state::Skarn,
    ui::kit::{rect, Rect},
};

/// The bar's strip per output (by name), empty while the panel is off, so that S1's work area
/// is what it was.
#[derive(Debug, Default)]
pub struct BarZone {
    /// The bar's height (logical) on each output that shows a bar.
    heights: BTreeMap<String, i32>,
}

impl BarZone {
    /// The bar's strip on `output` (output-local logical), or `None` when it shows no bar.
    pub fn strip(&self, output: &Output) -> Option<Rect> {
        let height = *self.heights.get(&output.name())?;
        let (size, _) = crate::ui::output_logical(output)?;
        strip(size.w, size.h, height)
    }

    /// The bar's height on `output`, 0 when it shows no bar.
    pub fn height(&self, output: &str) -> i32 {
        self.heights.get(output).copied().unwrap_or(0)
    }

    /// Whether no output has a strip.
    pub fn is_empty(&self) -> bool {
        self.heights.is_empty()
    }

    /// Sets the bar's height on `output` (0: no bar); whether that changed anything.
    fn set(&mut self, output: &str, height: i32) -> bool {
        let before = if height > 0 {
            self.heights.insert(output.to_owned(), height)
        } else {
            self.heights.remove(output)
        };
        before.unwrap_or(0) != height.max(0)
    }
}

/// The strip of a bar `height` high on an output of `w` × `h` (logical): its bottom rows, the
/// whole width. Worked out by the host's own placement, so the zone and the drawn strip can
/// never disagree (02 §8.2).
fn strip(w: i32, h: i32, height: i32) -> Option<Rect> {
    let strip = place(&Place::BarStrip, (w, height).into(), rect(0, 0, w, h), None);
    (!strip.size.is_empty()).then_some(strip)
}

/// The windows' area on an output at `output` (global logical): `layers`, the area the layer
/// surfaces' exclusive zones leave (global, S1's work area), less the rows from the top of the
/// bar's `strip` (output-local) down.
///
/// Should nothing be left (a bar as high as the output), the layers' area stands: windows under
/// a bar are better than windows with no room at all, as S1 decided for the layers.
pub fn windows_area(output: Rect, layers: Rect, strip: Option<Rect>) -> Rect {
    let Some(strip) = strip.filter(|strip| !strip.size.is_empty()) else {
        return layers;
    };
    let above = rect(
        output.loc.x,
        output.loc.y,
        output.size.w,
        strip.loc.y.clamp(0, output.size.h),
    );
    match layers.intersection(above) {
        Some(area) if !area.size.is_empty() => area,
        _ => layers,
    }
}

impl Skarn {
    /// Brings the zone up to date with the panel: a strip of the theme's bar height on every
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
        self.panel.zone.heights.retain(|name, _| names.contains(name));
        let mut moved = Vec::new();
        for (output, name) in outputs.iter().zip(&names) {
            let shows = self.panel.enabled && self.panel.config.outputs.includes(name);
            // What the windows lose follows the bar's *targets* (flat or floating, able to hide
            // or not), never the animation between them: `crate::panel::react`.
            let height = if shows {
                crate::panel::react::zone_height(
                    self.panel.theme.bar_shape(),
                    self.panel.config.visibility,
                    self.panel.host.bar_flat_target(name),
                )
            } else {
                0
            };
            if self.panel.zone.set(name, height) {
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

    #[test]
    fn the_strip_is_the_bottom_rows_of_the_output() {
        assert_eq!(strip(2560, 1440, 46), Some(rect(0, 1394, 2560, 46)));
        // Never more than the output.
        assert_eq!(strip(800, 30, 46), Some(rect(0, 0, 800, 30)));
        assert_eq!(strip(800, 600, 0), None);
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
    fn setting_a_height_says_whether_it_changed() {
        let mut zone = BarZone::default();
        assert!(!zone.set("A", 0));
        assert!(zone.set("A", 46));
        assert!(!zone.set("A", 46));
        assert_eq!(zone.height("A"), 46);
        assert!(zone.set("A", 60));
        assert!(zone.set("A", 0));
        assert!(zone.is_empty());
        assert_eq!(zone.height("A"), 0);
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
        assert_eq!(harness.state.panel.zone.height("OUT-1"), 46);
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
        assert_eq!(harness.state.panel.zone.height("OUT-1"), 54);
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
        assert_eq!(harness.state.panel.zone.height("OUT-1"), 60);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 660)));
        // A zero margin, floating, takes the bar's height alone.
        let mut flush = taller.clone();
        flush.panel.margin = 0;
        apply(&mut harness, &docked, &flush);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 660)));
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
        assert_eq!(harness.state.panel.zone.height("OUT-2"), 46);
        harness.state.space.unmap_output(&second);
        harness.state.on_output_removed(&second);
        harness.state.panel_zone_sync();
        assert_eq!(harness.state.panel.zone.height("OUT-2"), 0);
        assert_eq!(harness.state.panel.zone.height("OUT-1"), 46);
    }
}
