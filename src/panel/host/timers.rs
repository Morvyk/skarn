//! What wakes the host (02 §9.3, §10.2, §10.4; A15): the wall clock's ticks, its own timer for
//! frames wanted further than one frame away, the font loader's ping and its own flush ping.
//!
//! None of them runs while nothing moves. The wall clock is attached while the panel is on and
//! fires at the next minute (the next second only while a visible surface shows seconds, or at an
//! instant a surface names); the host's timer is armed only while a surface named a later
//! instant its content changes at; the pings fire once per event. Each fire counts in
//! `panel-stats`' `timer_wakeups` (the pings are not timers and do not).

use std::time::Duration;

use smithay::{
    output::Output,
    reexports::calloop::{
        ping::make_ping,
        timer::{TimeoutAction, Timer},
        RegistrationToken,
    },
};
use tracing::warn;

use crate::{
    state::Skarn,
    ui::kit::time::{Tick, WallClock, WallClockOverride},
};

/// The host's own timer: armed for the earliest frame a surface wants later than one frame from
/// the render that found it (02 §10.2).
#[derive(Debug, Default)]
pub(crate) struct HostTimer {
    token: Option<RegistrationToken>,
    /// When it fires (monotonic).
    at: Option<Duration>,
    /// The pings are on the event loop (they are made once and stay).
    pings: bool,
}

/// The panel's wall clock in the loop's data, for its timer.
fn wall_clock(state: &mut Skarn) -> &mut WallClock {
    &mut state.panel.clock
}

impl Skarn {
    /// The panel was switched on: the wall clock's timer, and once for the session the pings of
    /// the font loader and of the host's flush.
    pub(super) fn panel_attach_timers(&mut self) {
        if !self.panel.clock.is_attached() {
            if let Err(err) = self
                .panel
                .clock
                .attach(&self.handle, wall_clock, Skarn::panel_wall_tick)
            {
                warn!("cannot arm the panel's wall clock ({err}); the clock is updated with other repaints");
            }
            self.panel.clock.sync_offsets(&mut self.decorations);
        }
        if std::mem::replace(&mut self.panel.host.timer.pings, true) {
            return;
        }
        // The fonts load on a thread; the panel lays out provisionally until they are there
        // (L7), and again at once when they are.
        if let Some(fonts) = self.decorations.take_fonts_loaded() {
            if let Err(err) = self
                .handle
                .insert_source(fonts, |_, _, state: &mut Skarn| state.panel_fonts_loaded())
            {
                warn!("cannot watch the font loader ({err}); the panel's text shows at its next repaint");
            }
        }
        match make_ping() {
            Ok((ping, source)) => {
                match self
                    .handle
                    .insert_source(source, |_, _, state: &mut Skarn| state.panel_host_flush())
                {
                    Ok(_) => self.panel.host.wake = Some(ping),
                    Err(err) => warn!("cannot watch the panel's host ({err}); its changes wait for other events"),
                }
            }
            Err(err) => warn!("cannot make the panel's wake-up ({err}); its changes wait for other events"),
        }
    }

    /// The panel was switched off: no timer is left.
    pub(super) fn panel_detach_timers(&mut self) {
        self.panel.clock.detach();
        if let Some(token) = self.panel.host.timer.token.take() {
            self.handle.remove(token);
        }
        self.panel.host.timer.at = None;
    }

    /// The fonts are loaded: everything laid out while they loaded is laid out and drawn again.
    fn panel_fonts_loaded(&mut self) {
        if self.panel.host.is_empty() {
            return;
        }
        self.panel.host.invalidate_all();
        self.panel_host_flush();
    }

    /// A tick of the panel's wall clock (`WallClock`'s timer, A15): the surfaces that show and
    /// whose content moved on are laid out and drawn again, all of them when the time jumped
    /// (a clock step, a resume). Nothing is drawn for a tick that changed nothing visible.
    pub fn panel_wall_tick(&mut self, tick: Tick) {
        self.panel.stats.timer_wakeups += 1;
        // The components' time moves on first: what shows something else is laid out again.
        self.panel_ui_tick();
        let (host, source) = self.panel.host_and_source();
        host.wall_tick(source, tick.stepped);
        self.panel_host_flush();
    }

    /// `set-wall-clock` (A13): the panel's clock runs from `set` (or from the system's clock again
    /// with `None`); its timer re-arms at once, and everything showing the time is drawn again.
    /// Monotonic timers are untouched.
    pub fn panel_set_wall_clock(&mut self, set: Option<WallClockOverride>) {
        let now: Duration = self.clock.now().into();
        self.panel.clock.set_override(set, now);
        self.panel_ui_tick();
        let (host, source) = self.panel.host_and_source();
        host.wall_tick(source, true);
        self.panel_host_flush();
    }

    /// `output`'s idle render found that a visible surface wants a frame at `at` (monotonic),
    /// further away than one frame: the host's timer fires then and repaints the outputs that
    /// wanted it (02 §10.2). An earlier timer stands.
    pub(crate) fn panel_wake_at(&mut self, at: Duration) {
        let timer = &mut self.panel.host.timer;
        if timer.token.is_some() && timer.at.is_some_and(|armed| armed <= at) {
            return;
        }
        if let Some(token) = timer.token.take() {
            self.handle.remove(token);
        }
        let now: Duration = self.clock.now().into();
        let delay = at.saturating_sub(now);
        match self
            .handle
            .insert_source(Timer::from_duration(delay), |_, _, state: &mut Skarn| {
                state.panel.host.timer.token = None;
                state.panel.host.timer.at = None;
                state.panel_host_timer_fired();
                TimeoutAction::Drop
            }) {
            Ok(token) => {
                self.panel.host.timer.token = Some(token);
                self.panel.host.timer.at = Some(at);
            }
            Err(err) => warn!("cannot arm the panel's frame timer ({err}); its animations wait for other repaints"),
        }
    }

    /// The host's timer fired: the outputs whose wish is due are repainted (their surfaces are
    /// laid out again where their source said so); a later wish arms it again.
    fn panel_host_timer_fired(&mut self) {
        self.panel.stats.timer_wakeups += 1;
        let now: Duration = self.clock.now().into();
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        let mut later: Option<Duration> = None;
        for output in outputs {
            match self.panel.host.wish(&output.name()) {
                Some(at) if at <= now => self.schedule_repaint_output(&output),
                Some(at) => later = Some(later.map_or(at, |later| later.min(at))),
                None => {}
            }
        }
        if let Some(at) = later {
            self.panel_wake_at(at);
        }
    }
}
