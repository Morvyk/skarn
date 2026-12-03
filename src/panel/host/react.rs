//! The host's and the compositor's sides of the reactive bar ([`crate::panel::react`]): the
//! host keeps one [`BarReact`] per output and draws from it; the compositor gathers the facts
//! that move it (the windows of the shown workspace, the pointer, what the panel has open), steps
//! it, and brings the exclusive zone, the components' view of the output and its own wake-up
//! timer up to date.

use std::time::Duration;

use smithay::{
    output::Output,
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::{Logical, Point},
};
use tracing::warn;

use super::{Band, BarShape, ShellHost};
use crate::{
    panel::{
        config::PanelVisibility,
        react::{self, BarReact, Facts, Settings, Stepped},
        theme::PanelTheme,
    },
    state::Skarn,
    ui::kit::{rect, Rect},
    window as win,
};

impl ShellHost {
    /// The settings the bars read; they take effect at the next [`ShellHost::react_step`].
    pub fn set_react_settings(&mut self, settings: Settings) {
        self.react_settings = settings;
    }

    /// The settings as last set.
    pub fn react_settings(&self) -> Settings {
        self.react_settings
    }

    /// `output`'s bar state (a bar never stepped is shown and floating).
    pub fn react(&self, output: &str) -> BarReact {
        self.react.get(output).copied().unwrap_or_default()
    }

    /// Steps `output`'s bar with `facts` at `now`; the output is repainted when anything it
    /// draws moved.
    pub fn react_step(&mut self, output: &str, facts: &Facts, now: Duration) -> Stepped {
        let settings = self.react_settings;
        let stepped = self.react.entry(output.to_owned()).or_default().step(facts, &settings, now);
        if stepped.flat || stepped.shown {
            self.mark(output, Band::Bar);
            // The popups' strip follows the bar's target shape.
            self.repaint.insert(output.to_owned());
            self.invalidate_popups(output);
        }
        stepped
    }

    /// Sends `output`'s bar to flat before the window that makes it so is flagged maximized;
    /// whether the target moved.
    pub(crate) fn react_force_flat(&mut self, output: &str, now: Duration) -> bool {
        let duration = self.react_settings.duration;
        let moved = self.react.entry(output.to_owned()).or_default().flat.retarget(1.0, now, duration);
        if moved {
            self.mark(output, Band::Bar);
            self.invalidate_popups(output);
        }
        moved
    }

    /// The popups and toasts of `output` are laid out again at their next use (the strip they
    /// keep off moved).
    fn invalidate_popups(&mut self, output: &str) {
        for surface in self.surfaces.values_mut() {
            if surface.spec.output == output && surface.spec.band != Band::Bar {
                surface.stale = true;
            }
        }
    }

    /// `output`'s bar as drawn at `now`: the theme's shape, flattened as far as the bar is.
    pub(crate) fn bar_shape_at(&self, output: &str, theme: &PanelTheme, now: Duration) -> BarShape {
        self.react(output).shape(theme.bar_shape(), now)
    }

    /// The shape `output`'s bar is going to: its strip is what the zone reserves (in `always`)
    /// and what popups keep off.
    pub fn bar_target_shape(&self, output: &str, theme: &PanelTheme) -> BarShape {
        self.react(output).target_shape(theme.bar_shape())
    }

    /// Whether `output`'s bar is going to be flat (a maximized window is on it).
    pub fn bar_flat_target(&self, output: &str) -> bool {
        self.react(output).flat.target() > 0.5
    }

    /// Whether `output`'s bar takes the pointer: shown, not hiding.
    pub fn bar_takes_input(&self, output: &str) -> bool {
        self.react(output).takes_input()
    }

    /// Whether `output`'s bar is in the scene at `now` (a hidden bar is not drawn at all).
    pub fn bar_drawn(&self, output: &str, now: Duration) -> bool {
        self.react(output).visible(now)
    }

    /// Whether something of the panel is open on `output` that keeps a hiding bar shown: a
    /// popup, a menu, a tooltip, a toast, an OSD, or a surface that holds the keyboard.
    pub fn keeps_bar(&self, output: &str) -> bool {
        self.surfaces.values().any(|surface| {
            surface.spec.output == output && matches!(surface.spec.band, Band::Popup | Band::Toast | Band::Secure)
        }) || self
            .input
            .keyboard
            .as_ref()
            .and_then(|hold| self.surfaces.get(&hold.id))
            .is_some_and(|surface| surface.spec.output == output && surface.spec.band != Band::Bar)
    }

    /// How `output`'s bar is drawn at `now`: how far it is slid towards the output's edge it is
    /// along (logical pixels, x and y), how shown it is (its opacity), and whether it moves, so
    /// the next frame is wanted. It is slid by its card, the gap and its shadow when it is all
    /// the way hidden.
    pub(crate) fn bar_motion(&self, output: &str, theme: &PanelTheme, now: Duration) -> ((f32, f32), f32, bool) {
        let state = self.react(output);
        let shown = state.shown.value(now).clamp(0.0, 1.0);
        let shape = state.shape(theme.bar_shape(), now);
        let distance = (shape.reserved() + 16) as f32;
        (shape.slid(distance * (1.0 - shown)), shown, state.animating(now))
    }
}

impl Skarn {
    /// The windows' facts for `output` (global rectangles of the windows of its shown
    /// workspace): whether one is maximized, and the frames, for the overlap with the bar.
    fn panel_react_windows(&self, output: &Output, dodge: bool) -> (bool, Vec<Rect>) {
        let Some(geometry) = self.space.output_geometry(output) else {
            return (false, Vec::new());
        };
        let set = &self.workspaces.set;
        let mut maximized = false;
        let mut frames = Vec::new();
        for window in self.space.elements() {
            if win::is_override_redirect(window) {
                continue;
            }
            // The output a window counts for: the one its workspace is shown on, else where it is.
            let on = match set.workspace_of(window).and_then(|id| set.shown_on(id)) {
                Some(shown) => shown == output.name(),
                None => self.space.outputs_for_element(window).first() == Some(output),
            };
            if on && win::is_maximized_pending(window) && !win::is_fullscreen(window) {
                maximized = true;
            }
            if dodge {
                let frame = self
                    .window_frame(window)
                    .map(|(frame, _)| frame)
                    .or_else(|| self.space.element_geometry(window));
                if let Some(frame) = frame {
                    frames.push(rect(
                        frame.loc.x - geometry.loc.x,
                        frame.loc.y - geometry.loc.y,
                        frame.size.w,
                        frame.size.h,
                    ));
                }
            }
        }
        (maximized, frames)
    }

    /// Whether the pointer may reveal a hiding bar: a locked pointer (a game), a pointer held by
    /// a grab (a window being moved or resized, a drag and drop, a button held in a client) and
    /// Skarn's own dialogs never do.
    fn panel_pointer_may_reveal(&self) -> bool {
        self.active_pointer_constraint().map_or(true, |constraint| !constraint.locked)
            && !self.pointer.is_grabbed()
            && !self.ui.is_modal()
    }

    /// Brings every bar's state up to date with the windows, the pointer and what the panel has
    /// open (`[panel] visibility`, `reactive_maximized`), then the exclusive zone, the components'
    /// view and the wake-up for a running hide delay. Cheap and idempotent: called after window
    /// and workspace changes (the host's flush), pointer motion and the timer.
    pub fn panel_react_update(&mut self) {
        if !self.panel.enabled || self.panel.host.is_empty() {
            return;
        }
        let now: Duration = self.clock.now().into();
        let settings = Settings::of(&self.panel.config, self.panel.theme.bar_shape());
        self.panel.host.set_react_settings(settings);
        let dodge = settings.visibility == PanelVisibility::Dodge;
        let hides = settings.visibility.hides();
        let pointer = self.pointer.current_location();
        let may_reveal = hides && self.panel_pointer_may_reveal();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let (mut moved, mut wake) = (false, None::<Duration>);
        for output in outputs {
            let name = output.name();
            if self.panel.host.bar(&name).is_none() {
                continue;
            }
            let Some(geometry) = self.space.output_geometry(&output) else {
                continue;
            };
            let view = self.panel_output_view(&output);
            let covered = !view.lit || view.fullscreen || view.locked;
            let reactive = settings.reactive_maximized && settings.flattens;
            let (maximized, frames) = if reactive || dodge {
                self.panel_react_windows(&output, dodge)
            } else {
                (false, Vec::new())
            };
            let local = pointer - geometry.loc.to_f64();
            let on_output = self.space.output_under(pointer).next() == Some(&output);
            let theme = &self.panel.theme;
            let shape = self.panel.host.bar_target_shape(&name, theme);
            let (w, h) = (geometry.size.w, geometry.size.h);
            let strip = shape.strip(rect(0, 0, w, h));
            let bar = shape.card(strip);
            let facts = Facts {
                maximized,
                overlapped: dodge && react::overlaps(bar, frames),
                at_edge: may_reveal
                    && !covered
                    && on_output
                    && react::in_hot_zone(
                        (local.x, local.y),
                        (w, h),
                        shape.edge,
                        self.panel.config.autohide_hot_zone_px,
                    ),
                on_bar: hides && !covered && on_output && strip.to_f64().contains(local),
                held_open: self.panel.host.keeps_bar(&name),
                covered,
            };
            let stepped = self.panel.host.react_step(&name, &facts, now);
            moved |= stepped.flat || stepped.shown;
            wake = match (wake, stepped.wake) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
        if moved {
            // The strip the windows lose, and the components' view of each output's bar.
            self.panel_zone_sync();
            self.panel_desk_dirty();
        }
        self.panel_react_arm(wake);
    }

    /// The window about to be maximized on `output`: a flat bar's zone applies to the geometry it
    /// is about to get, not the next round's. Sets the bar's flat target and re-fits the others
    /// before the window's geometry is worked out, so it is configured once.
    pub(crate) fn panel_react_will_maximize(&mut self, output: &Output) {
        if !self.panel.enabled {
            return;
        }
        let name = output.name();
        let settings = Settings::of(&self.panel.config, self.panel.theme.bar_shape());
        if !settings.reactive_maximized || !settings.flattens || self.panel.host.bar(&name).is_none() {
            return;
        }
        let now: Duration = self.clock.now().into();
        self.panel.host.set_react_settings(settings);
        let view = self.panel_output_view(output);
        if !view.lit || view.fullscreen || view.locked {
            return;
        }
        if self.panel.host.react_force_flat(&name, now) {
            self.panel_zone_sync();
        }
    }

    /// Arms (or disarms) the timer that steps the bars again when a hide delay runs out.
    fn panel_react_arm(&mut self, wake: Option<Duration>) {
        let armed = self.panel.host.react_timer.as_ref().map(|(_, at)| *at);
        if armed == wake {
            return;
        }
        if let Some((token, _)) = self.panel.host.react_timer.take() {
            self.handle.remove(token);
        }
        let Some(at) = wake else {
            return;
        };
        let now: Duration = self.clock.now().into();
        let timer = Timer::from_duration(at.saturating_sub(now));
        match self.handle.insert_source(timer, |_, _, state: &mut Skarn| {
            state.panel.host.react_timer = None;
            state.panel.stats.timer_wakeups += 1;
            state.panel_react_update();
            state.panel_host_flush();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.panel.host.react_timer = Some((token, at)),
            Err(err) => warn!("cannot arm the panel's hide timer ({err}); the bar hides at the next event"),
        }
    }

    /// Pointer motion at `location`: only an autohiding or dodging bar reads it.
    pub(crate) fn panel_react_pointer(&mut self, _location: Point<f64, Logical>) {
        if self.panel.enabled && self.panel.config.visibility.hides() {
            self.panel_react_update();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use smithay::{desktop::Window, utils::Point};

    use crate::{
        config::Config,
        input::{seat_tests::Harness, InputSource},
        panel::host::{Band, Place, SurfaceSpec},
        ui::kit::rect,
    };

    /// `config` with the panel on and the delay of a hiding bar 0, so one step decides.
    fn panel(visibility: &str) -> Config {
        let mut config = Config::without_panel();
        config.general.panel = true;
        config.panel.visibility = serde_json::from_value(serde_json::json!(visibility)).unwrap();
        config.panel.autohide_delay_ms = 0;
        config.panel.reactive_duration_ms = 100;
        config
    }

    fn apply(harness: &mut Harness, old: &Config, new: &Config) {
        harness.state.apply_panel_config(old, new);
        harness.dispatch();
    }

    /// Lets the loop run what the hooks pinged: the host's flush steps the bars.
    fn settle(harness: &mut Harness) {
        harness.dispatch();
        harness.state.panel_host_flush();
        harness.dispatch();
    }

    fn asked_height(window: &Window) -> i32 {
        let toplevel = window.toplevel().expect("a Wayland window");
        toplevel.with_pending_state(|state| state.size).expect("a size").h
    }

    fn later(harness: &Harness) -> Duration {
        let now: Duration = harness.state.clock.now().into();
        now + Duration::from_secs(5)
    }

    fn point(x: f64, y: f64) -> Point<f64, smithay::utils::Logical> {
        (x, y).into()
    }

    #[test]
    fn a_maximized_window_flattens_the_bar_and_is_configured_once_to_the_flush_area() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let (off, on) = (Config::without_panel(), panel("always"));
        apply(&mut harness, &off, &on);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 666)));
        let mut app = harness.connect();
        let toplevel = app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        assert!(!harness.state.panel.host.bar_flat_target("OUT-1"));

        harness.state.maximize_window(&window);
        // The very first configure is the final one: the area above the flush 46 px bar.
        assert_eq!(asked_height(&window), 720 - 46);
        assert!(harness.state.panel.host.bar_flat_target("OUT-1"));
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 46);
        app.sync(&mut harness);
        toplevel.surface.commit();
        app.sync(&mut harness);
        // Rounds of the loop change nothing: no ping-pong between the bar and the window.
        for _ in 0..4 {
            settle(&mut harness);
            assert_eq!(asked_height(&window), 720 - 46);
            assert!(harness.state.panel.host.bar_flat_target("OUT-1"));
            assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 674)));
        }
        // The bar glides: floating at the start, flush after its duration, the strip its target.
        let theme = harness.state.panel.theme.clone();
        let host = &harness.state.panel.host;
        let end = later(&harness);
        let flush = host.bar_shape_at("OUT-1", &theme, end);
        assert_eq!((flush.margin, flush.radius, flush.floating, flush.reserved()), (0, 0, false, 46));
        assert_eq!(host.bar_target_shape("OUT-1", &theme).reserved(), 46);
        // The layout asked of the components says so too.
        assert!(harness.state.panel_desk_view().output("OUT-1").unwrap().bar_flat);

        // Unmaximized: it floats again and the strip grows back.
        harness.state.unmaximize_window(&window);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_flat_target("OUT-1"));
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 54);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 666)));
        let shape = harness.state.panel.host.bar_shape_at("OUT-1", &theme, end + Duration::from_secs(5));
        assert_eq!((shape.margin, shape.radius, shape.floating), (8, theme.bar_radius, true));
    }

    #[test]
    fn each_output_reacts_to_its_own_windows_and_a_workspace_switch_unflattens() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let a = harness.add_output("A", (1280, 720), (0, 0));
        let b = harness.add_output("B", (1280, 720), (1280, 0));
        apply(&mut harness, &Config::without_panel(), &panel("always"));
        let mut app = harness.connect();
        app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.maximize_window(&window);
        settle(&mut harness);
        let on_a = harness.state.panel.host.bar_flat_target("A");
        let on_b = harness.state.panel.host.bar_flat_target("B");
        assert_ne!(on_a, on_b, "only the output the window is on is flat");
        let (flat, floating) = if on_a { (&a, &b) } else { (&b, &a) };
        assert_eq!(harness.state.work_area(flat).unwrap().size.h, 720 - 46);
        assert_eq!(harness.state.work_area(floating).unwrap().size.h, 720 - 54);

        // The window's workspace is hidden: the bar floats again.
        let action: skarn_ipc::Action = r#"{"focus-workspace": 9}"#.parse().unwrap();
        let _ = harness
            .state
            .run_action(&action, &crate::ipc::actions::ActionContext::bind());
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_flat_target("A"));
        assert!(!harness.state.panel.host.bar_flat_target("B"));
    }

    #[test]
    fn the_key_off_leaves_the_bar_floating_under_a_maximized_window() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let mut on = panel("always");
        on.panel.reactive_maximized = false;
        apply(&mut harness, &Config::without_panel(), &on);
        let mut app = harness.connect();
        app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.maximize_window(&window);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_flat_target("OUT-1"));
        assert_eq!(asked_height(&window), 720 - 54);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 666)));
        // Switching it on in a reload flattens the bar and fits the window again.
        let mut reactive = on.clone();
        reactive.panel.reactive_maximized = true;
        apply(&mut harness, &on, &reactive);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_flat_target("OUT-1"));
        assert_eq!(asked_height(&window), 720 - 46);
    }

    #[test]
    fn a_hiding_bar_reserves_nothing_and_the_edge_shows_it() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let (off, autohide) = (Config::without_panel(), panel("autohide"));
        apply(&mut harness, &off, &autohide);
        harness.state.pointer_motion_to(point(640.0, 300.0), 0, InputSource::Physical);
        settle(&mut harness);
        assert_eq!(harness.state.panel.zone.reserved("OUT-1"), 0);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 720)));
        let host = &harness.state.panel.host;
        assert!(!host.bar_takes_input("OUT-1"), "hidden with a delay of 0");
        // A hidden bar takes nothing: the strip is the windows' and the wallpaper's.
        assert!(host.hit(Band::Bar, "OUT-1", point(640.0, 700.0)).is_none());
        assert!(!host.bar_drawn("OUT-1", later(&harness)));

        // The pointer touches the bottom edge (the last 2 rows): the bar is shown and takes it.
        harness.state.pointer_motion_to(point(640.0, 719.0), 0, InputSource::Physical);
        let host = &harness.state.panel.host;
        assert!(host.bar_takes_input("OUT-1"));
        assert!(host.bar_drawn("OUT-1", later(&harness)));
        settle(&mut harness);
        assert!(harness.state.panel.host.hit(Band::Bar, "OUT-1", point(640.0, 700.0)).is_some());
        // The zone is still nothing: the bar overlays.
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 720)));

        // Off the bar and out of the zone: gone again (a delay of 0).
        harness.state.pointer_motion_to(point(640.0, 300.0), 0, InputSource::Physical);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        // The rows above the hot zone do not reveal it.
        harness.state.pointer_motion_to(point(640.0, 716.0), 0, InputSource::Physical);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"), "3 rows from the edge is out");
        // The corner reveals it.
        harness.state.pointer_motion_to(point(1279.0, 719.0), 0, InputSource::Physical);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
    }

    #[test]
    fn anything_open_keeps_a_hiding_bar_shown() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("OUT-1", (1280, 720), (0, 0));
        apply(&mut harness, &Config::without_panel(), &panel("autohide"));
        harness.state.pointer_motion_to(point(640.0, 300.0), 0, InputSource::Physical);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        // A popup (a menu, a tooltip) opens, as a key binding opens one with the pointer away.
        let now: Duration = harness.state.clock.now().into();
        let popup = harness
            .state
            .panel
            .host
            .open(SurfaceSpec::new(Band::Popup, "OUT-1", Place::Centred), now);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        // Closed: gone.
        harness.state.panel.host.close(popup);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        // A toast keeps it as well.
        let toast = harness
            .state
            .panel
            .host
            .open(SurfaceSpec::new(Band::Toast, "OUT-1", Place::Centred), now);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        harness.state.panel.host.close(toast);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
    }

    #[test]
    fn a_dodging_bar_hides_under_a_window_and_returns_when_it_leaves() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        apply(&mut harness, &Config::without_panel(), &panel("dodge"));
        let mut app = harness.connect();
        app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.pointer_motion_to(point(640.0, 100.0), 0, InputSource::Physical);
        // The window is up in the output, clear of the bar's rectangle: shown.
        harness.state.map_window(&window, (100, 100).into(), false);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 720)), "no strip in dodge either");

        // Moved over the bar: hidden.
        harness.state.map_window(&window, (100, 600).into(), false);
        settle(&mut harness);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        // The edge reveals it for as long as the pointer is there.
        harness.state.pointer_motion_to(point(640.0, 719.0), 0, InputSource::Physical);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        harness.state.pointer_motion_to(point(640.0, 100.0), 0, InputSource::Physical);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        // Moved away: shown again.
        harness.state.map_window(&window, (100, 100).into(), false);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
    }

    #[test]
    fn a_fullscreen_window_covers_a_hiding_bar_and_the_edge_does_not_reveal_it() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        harness.add_output("OUT-1", (1280, 720), (0, 0));
        apply(&mut harness, &Config::without_panel(), &panel("autohide"));
        let mut app = harness.connect();
        app.window(&mut harness, 400, 300);
        let window = harness.state.space.elements().next().cloned().expect("the window");
        harness.state.pointer_motion_to(point(640.0, 719.0), 0, InputSource::Physical);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        harness.state.fullscreen_window_on(&window, None, None);
        settle(&mut harness);
        // Covered: the edge reveals nothing.
        harness.state.pointer_motion_to(point(641.0, 719.0), 0, InputSource::Physical);
        assert!(!harness.state.panel.host.bar_takes_input("OUT-1"));
        assert!(!harness.state.panel.host.visible("OUT-1").bar);
    }

    #[test]
    fn a_reload_to_always_shows_the_bar_and_gives_the_strip_back() {
        let Some(mut harness) = Harness::new() else {
            return;
        };
        let output = harness.add_output("OUT-1", (1280, 720), (0, 0));
        let (autohide, always) = (panel("autohide"), panel("always"));
        apply(&mut harness, &Config::without_panel(), &autohide);
        settle(&mut harness);
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 720)));
        apply(&mut harness, &autohide, &always);
        settle(&mut harness);
        assert!(harness.state.panel.host.bar_takes_input("OUT-1"));
        assert_eq!(harness.state.work_area(&output), Some(rect(0, 0, 1280, 666)));
    }
}
