//! Toasts (03 §6.6.4, contract A18): a notification that arrives while nothing stands in the way
//! shows as its card on the focused output, in the corner at the bar's end and beside the bar
//! (bottom right above a bar along the bottom; [`ToastStack`] has the other edges), for its
//! reading time, with a line along its bottom edge shrinking as the time runs out.
//!
//! # Timers
//!
//! Skarn owns every toast's timer (01 ARC-19), on the monotonic clock: a [`ToastTimer`] runs while
//! the toast shows and stops while the pointer is on it. Nothing wakes for a timer of its own:
//! the toast's surface names the instant its line next draws another pixel, or its time runs
//! out ([`Toasts::next_change`]); the host paints then, and the flush after that paint hides a
//! toast whose time is up ([`Skarn::panel_toasts_sync`]). A critical toast has no line and never
//! times out.
//!
//! # What toasts
//!
//! A notification the helper announces (`NotificationArrived`, not a snapshot's replay after a
//! restart) toasts unless [`rules::ToastGate`] says otherwise: Do Not Disturb (critical ones
//! through with `critical_in_dnd`), the lock, the history open, a fullscreen window on the focused
//! output. While the last three hold, the toasts that show hide at once; they are all in the
//! history (transient ones excepted, which only toast). A notification replaced while it toasts
//! restarts its toast. Hidden, dismissed by its sender or pushed past three quarters of the
//! output's height ([`ToastStack`]), a toast is gone; its notification stays in the history.

use std::{cell::Cell, sync::Arc, time::Duration};

use skarn_panel_proto::panel::{Domain, NotifId};
use smithay::utils::{Logical, Point, Size};
use tracing::debug;

use super::{
    click, draw_card, rules, toast_duration, Card, CardClick, CardDraw, CardKind, CardLayout, TOAST_BODY_LINES,
};
use crate::{
    panel::{
        component::{Intent, PanelActivation, PopupId, UiSurface, World},
        config::PanelPosition,
        core::model::PanelModel,
        host::{
            AnchorSpec, Band, Dismiss, Place, ShadowStyle, ShellHost, ShellId, SurfaceSpec, ToastStack, Veil, WallWants,
        },
    },
    state::Skarn,
    ui::kit::{
        layout::LayoutCx,
        measure::{MeasureCache, TextMeasure},
        rect,
        time::{Quantised, Transition},
        widget_id,
        widgets::{progress::progress_fill, Ctx},
        Frame, WidgetId,
    },
};

/// A toast's width (03 §6.6.4), less on an output too narrow for it.
pub const TOAST_WIDTH: i32 = 380;
/// The time line's height, and how far in from the card's rounded corners it runs.
const LINE_HEIGHT: i32 = 2;
const LINE_INSET: i32 = 4;
/// How far a toast slides in as it fades in (150 ms): from the output's side edge it is at, the
/// right one except beside a bar along the left.
const SLIDE: i32 = 24;

/// The time line's primitive.
pub(crate) const TOAST_LINE: WidgetId = widget_id("toast/line");

/// A toast's time (see the module documentation): `duration` (`None`: critical, no timeout), how
/// much of it ran before the last pause, and since when it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToastTimer {
    duration: Option<Duration>,
    elapsed_before: Duration,
    running_since: Option<Duration>,
}

impl ToastTimer {
    /// A timer of `duration` running from `now`.
    pub fn start(duration: Option<Duration>, now: Duration) -> ToastTimer {
        ToastTimer {
            duration,
            elapsed_before: Duration::ZERO,
            running_since: Some(now),
        }
    }

    /// How long it ran by `now`.
    pub fn elapsed(&self, now: Duration) -> Duration {
        self.elapsed_before
            + self
                .running_since
                .map_or(Duration::ZERO, |since| now.saturating_sub(since))
    }

    /// What is left at `now`; `None` without a timeout.
    pub fn remaining(&self, now: Duration) -> Option<Duration> {
        self.duration.map(|duration| duration.saturating_sub(self.elapsed(now)))
    }

    /// The part of its time left at `now`, 0 to 1 (1 without a timeout).
    pub fn fraction(&self, now: Duration) -> f32 {
        match (self.duration, self.remaining(now)) {
            (Some(duration), Some(left)) if !duration.is_zero() => (left.as_secs_f64() / duration.as_secs_f64()) as f32,
            (Some(_), _) => 0.0,
            (None, _) => 1.0,
        }
    }

    /// Whether its time is up at `now`.
    pub fn expired(&self, now: Duration) -> bool {
        self.remaining(now) == Some(Duration::ZERO)
    }

    pub fn running(&self) -> bool {
        self.running_since.is_some()
    }

    /// Stops it at `now` (the pointer came onto the toast).
    pub fn pause(&mut self, now: Duration) {
        if let Some(since) = self.running_since.take() {
            self.elapsed_before += now.saturating_sub(since);
        }
    }

    /// Runs it again from `now`.
    pub fn resume(&mut self, now: Duration) {
        if self.running_since.is_none() {
            self.running_since = Some(now);
        }
    }

    /// The instant its time runs out, while it runs.
    pub fn expiry(&self) -> Option<Duration> {
        let (duration, since) = (self.duration?, self.running_since?);
        Some(since + duration.saturating_sub(self.elapsed_before))
    }

    /// The next instant after `now` its line, `width` logical pixels at full time, draws another
    /// pixel ([`progress_fill`]'s whole pixels), or its time runs out; `None` while it stands.
    pub fn next_change(&self, now: Duration, width: i32) -> Option<Duration> {
        let expiry = self.expiry()?;
        if expiry <= now {
            return Some(now);
        }
        let quantised = Quantised {
            px_per_unit: width.max(1) as f32,
        };
        let step = quantised.next_change(|t| self.fraction(t), now, expiry);
        Some(step.map_or(expiry, |step| step.min(expiry)))
    }
}

/// One toast.
#[derive(Debug)]
pub struct Toast {
    pub card: Arc<Card>,
    pub timer: ToastTimer,
    /// Its surface, once it shows.
    pub surface: Option<ShellId>,
    /// Where it was placed, output-local.
    place: Option<Point<i32, Logical>>,
    /// The age its last layout showed.
    age: String,
    /// Its time line's width at full time, as last laid out.
    line: Cell<i32>,
}

/// The toasts and what they need (see the module documentation).
#[derive(Debug, Default)]
pub struct Toasts {
    /// Oldest first.
    list: Vec<Toast>,
    /// The output they show on: the focused one when they were placed.
    output: Option<String>,
    /// The helper restarted: actions are disabled.
    stale: bool,
    /// The widths and paragraphs the placement measured.
    measure: MeasureCache,
}

/// The toasts' width on an output `output_w` wide.
fn toast_width(output_w: i32) -> i32 {
    TOAST_WIDTH.min(output_w - 2 * ToastStack::default().side).max(1)
}

impl Toasts {
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The toasts, oldest first.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn iter(&self) -> impl Iterator<Item = &Toast> {
        self.list.iter()
    }

    /// The toast of surface `id`.
    pub fn of_surface(&self, id: ShellId) -> Option<&Toast> {
        self.list.iter().find(|toast| toast.surface == Some(id))
    }

    /// A toast of `card` running for `duration` from `now`, newest of all. A notification already
    /// toasting is replaced in place and its time starts again: its surface is returned, to be
    /// laid out again.
    pub fn arrive(&mut self, card: Arc<Card>, duration: Option<Duration>, now: Duration) -> Option<ShellId> {
        if let Some(toast) = self.list.iter_mut().find(|toast| toast.card.id == card.id) {
            toast.card = card;
            toast.timer = ToastTimer::start(duration, now);
            return toast.surface;
        }
        self.list.push(Toast {
            card,
            timer: ToastTimer::start(duration, now),
            surface: None,
            place: None,
            age: String::new(),
            line: Cell::new(0),
        });
        None
    }

    /// Whether notification `id` toasts.
    pub fn shows(&self, id: NotifId) -> bool {
        self.list.iter().any(|toast| toast.card.id == id)
    }

    /// Takes notification `id`'s toast away; its surface, if it has one, is to be closed.
    pub fn hide(&mut self, id: NotifId) -> Option<ShellId> {
        let index = self.list.iter().position(|toast| toast.card.id == id)?;
        self.list.remove(index).surface
    }

    /// Takes every toast away; their surfaces are to be closed.
    pub fn clear(&mut self) -> Vec<ShellId> {
        self.list.drain(..).filter_map(|toast| toast.surface).collect()
    }

    /// Surface `id` closed without the toasts closing it (the output went away): its toast goes.
    pub fn forget_surface(&mut self, id: ShellId) {
        self.list.retain(|toast| toast.surface != Some(id));
    }

    /// The helper's model changed: toasts of notifications gone go (their sender closed them, or
    /// the history was cleared), the others show what the model says now. Returns the surfaces
    /// to close and those to lay out again.
    pub fn model_changed(&mut self, model: &PanelModel, world: &World) -> (Vec<ShellId>, Vec<ShellId>) {
        self.stale = model.domain(Domain::Notifications).stale;
        let (mut gone, mut changed) = (Vec::new(), Vec::new());
        self.list.retain_mut(|toast| {
            let Some(notification) = model.notification(&toast.card.id) else {
                gone.extend(toast.surface);
                return false;
            };
            let card = Card::new(notification, model, &world.desk);
            if card != *toast.card {
                toast.card = Arc::new(card);
                changed.extend(toast.surface);
            }
            true
        });
        (gone, changed)
    }

    /// The wall clock ticked: the surfaces whose age label reads something else now.
    pub fn wall_changed(&mut self, world: &World) -> Vec<ShellId> {
        let mut changed = Vec::new();
        for toast in &mut self.list {
            let age = toast.card.age(world.wall.unix_ms);
            if age != toast.age {
                toast.age = age;
                changed.extend(toast.surface);
            }
        }
        changed
    }

    // ---- the surfaces (through PanelUi's ShellSource) -----------------------------------

    /// The size of toast surface `id` on an output `lcx.host` wide.
    pub fn size(&self, id: ShellId, world: &World, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.of_surface(id) {
            Some(toast) => {
                let width = toast_width(lcx.host.w);
                CardLayout::new(
                    &toast.card,
                    width,
                    TOAST_BODY_LINES,
                    lcx.measure,
                    &world.theme,
                    lcx.theme,
                )
                .size
            }
            None => Size::default(),
        }
    }

    /// The frame of toast surface `id`: its card, and its time line at `lcx.now`.
    pub fn layout(&self, id: ShellId, world: &World, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let Some(toast) = self.of_surface(id) else {
            return frame;
        };
        let laid = CardLayout::new(
            &toast.card,
            size.w,
            TOAST_BODY_LINES,
            lcx.measure,
            &world.theme,
            lcx.theme,
        );
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        let draw = CardDraw {
            kind: CardKind::Toast,
            now_unix_ms: world.wall.unix_ms,
            stale: self.stale,
            theme: &world.theme,
        };
        draw_card(&mut frame, &ctx, &toast.card, &laid, (0, 0).into(), &draw);
        if toast.timer.duration.is_some() {
            // 2 px of `accent` along the bottom edge, as long as the time left (03 §6.6.4).
            let width = (size.w - 2 * LINE_INSET).max(1);
            toast.line.set(width);
            let filled = progress_fill(width, toast.timer.fraction(lcx.now));
            // At nothing, a transparent pixel keeps the line's element in its place.
            let (w, colour) = if filled > 0 {
                (filled, world.theme.accent)
            } else {
                (1, crate::decor::Rgba::rgba(0, 0, 0, 0))
            };
            frame.fill(
                (TOAST_LINE, 0),
                rect(LINE_INSET, size.h - LINE_HEIGHT, w, LINE_HEIGHT),
                colour,
                [1.0; 4],
            );
        }
        frame
    }

    /// When toast surface `id` changes by itself: its line's next pixel or its end.
    pub fn next_change(&self, id: ShellId, now: Duration) -> Option<Duration> {
        let toast = self.of_surface(id)?;
        let width = match toast.line.get() {
            0 => TOAST_WIDTH - 2 * LINE_INSET,
            width => width,
        };
        toast.timer.next_change(now, width)
    }

    /// What toast surface `id`'s age label asks of the wall clock (A15).
    pub fn wall_wants(&self, id: ShellId, now_unix_ms: i64) -> WallWants {
        self.of_surface(id)
            .map(|toast| toast.card.wall_wants(now_unix_ms))
            .unwrap_or_default()
    }

    /// Toast surface `id`'s anchors: `toast:<id>` (the surface, L31), its age, close button and
    /// actions.
    pub fn anchors(&self, id: ShellId, world: &World) -> Vec<AnchorSpec> {
        self.of_surface(id)
            .map(|toast| toast.card.anchors("toast", true, world.wall.unix_ms, self.stale))
            .unwrap_or_default()
    }

    /// What screen captures must not show of toast surface `id`: all of it when its notification
    /// comes from a window marked "no screen cast" ([`Card::veiled`]).
    pub fn veil(&self, id: ShellId, world: &World) -> Veil {
        match self.of_surface(id) {
            Some(toast) if toast.card.veiled(&world.desk) => Veil::All,
            _ => Veil::None,
        }
    }

    /// Where the toasts go on an output of `bounds` with the bar's strip `bar` (output-local),
    /// for a bar along `edge`: in the corner at the bar's end, newest nearest the bar
    /// ([`ToastStack`]); the oldest that do not fit are left out.
    fn stack(
        &mut self,
        deco: &mut crate::decor::Decorations,
        world: &World,
        bounds: crate::ui::kit::Rect,
        bar: Option<crate::ui::kit::Rect>,
        edge: PanelPosition,
    ) -> Vec<(NotifId, Point<i32, Logical>)> {
        let kit = world.theme.kit();
        let width = toast_width(bounds.size.w);
        let mut measure = TextMeasure::new(deco, &mut self.measure);
        let sizes: Vec<Size<i32, Logical>> = self
            .list
            .iter()
            .rev()
            .map(|toast| CardLayout::new(&toast.card, width, TOAST_BODY_LINES, &mut measure, &world.theme, &kit).size)
            .collect();
        let origins = ToastStack::default().layout(&sizes, bounds, bar, edge);
        self.list.iter().rev().map(|toast| toast.card.id).zip(origins).collect()
    }

    /// Places the toasts on `output` (see [`Toasts::stack`]) at monotonic `now`: moved there whole
    /// when they were on another, the oldest that do not fit taken away, the new ones opened in
    /// the toast band where they go (`Place::Fixed`), the others moved there. Returns the
    /// surfaces opened and those to close.
    pub(crate) fn place(
        &mut self,
        host: &mut ShellHost,
        deco: &mut crate::decor::Decorations,
        world: &World,
        output: Option<&str>,
        now: Duration,
    ) -> (Vec<ShellId>, Vec<ShellId>) {
        let (mut opened, mut gone) = (Vec::new(), Vec::new());
        if self.output.as_deref() != output {
            for toast in &mut self.list {
                gone.extend(toast.surface.take());
                toast.place = None;
            }
            self.output = output.map(str::to_owned);
        }
        let Some((output, facts)) = output.and_then(|name| Some((name, world.desk.output(name)?))) else {
            return (opened, gone);
        };
        let (w, h) = (facts.logical.size.w, facts.logical.size.h);
        let bounds = rect(0, 0, w, h);
        // The bar's strip where the output has a bar: the `reserved` rows or columns along the
        // bar's edge (`BarShape::strip`), known before the bar was first laid out.
        let flat = if facts.bar_flat { 1.0 } else { 0.0 };
        let shape = world.theme.bar_shape().flattened(flat);
        let bar = host.bar(output).map(|_| shape.strip(bounds));
        let placed = self.stack(deco, world, bounds, bar, shape.edge);
        // In from the side of the output the stack is at.
        let slide = if ToastStack::at_left(shape.edge) { -SLIDE } else { SLIDE };
        // The oldest that do not fit hide (03 §6.6.4's cap).
        self.list.retain_mut(|toast| {
            let keep = placed.iter().any(|(id, _)| *id == toast.card.id);
            if !keep {
                gone.extend(toast.surface);
            }
            keep
        });
        for toast in &mut self.list {
            let Some(&(_, origin)) = placed.iter().find(|(id, _)| *id == toast.card.id) else {
                continue;
            };
            match toast.surface {
                Some(id) if toast.place != Some(origin) => host.update(id, |spec| spec.place = Place::Fixed(origin)),
                Some(_) => {}
                None => {
                    let spec = SurfaceSpec {
                        dismiss: Dismiss::Explicit,
                        shadow: Some(ShadowStyle::TOAST),
                        animation: Some(Transition::toast(slide)),
                        ..SurfaceSpec::new(Band::Toast, output, Place::Fixed(origin))
                    };
                    let id = host.open(spec, now);
                    toast.surface = Some(id);
                    opened.push(id);
                }
            }
            toast.place = Some(origin);
        }
        (opened, gone)
    }
}

impl Skarn {
    /// A notification arrived (`PanelEvent::NotificationArrived`): it toasts when the gate lets
    /// it (see the module documentation); one replaced while it toasts starts again. One the
    /// model no longer holds (dismissed in the same batch, HLP.3) is ignored.
    pub(crate) fn panel_notification_arrived(&mut self, id: NotifId, replaced: bool) {
        let now: Duration = self.clock.now().into();
        let gate = self.panel_toast_gate();
        let panel = &mut self.panel;
        let Some(notification) = panel.core.model.notification(&id) else {
            debug!(id = id.0, "a notification gone before it could toast");
            return;
        };
        let ui = &mut panel.ui;
        let card = Arc::new(Card::new(notification, &panel.core.model, &ui.world.desk));
        let duration = toast_duration(notification, &ui.world);
        if replaced && ui.toasts.shows(id) {
            if let Some(surface) = ui.toasts.arrive(card, duration, now) {
                ui.bump(&mut panel.host, surface);
            }
            return;
        }
        if gate.lets_through(card.critical) {
            ui.toasts.arrive(card, duration, now);
            panel.host.wake();
        }
    }

    /// What stands in the way of toasts now.
    fn panel_toast_gate(&self) -> rules::ToastGate {
        let ui = &self.panel.ui;
        let desk = &ui.world.desk;
        let focused = desk.focused_output.as_deref();
        rules::ToastGate {
            dnd: self.panel.core.model.prefs().is_some_and(|prefs| prefs.dnd),
            critical_in_dnd: ui.world.config.notifications.critical_in_dnd,
            locked: desk.locked || self.is_locked(),
            history_open: ui
                .popup
                .as_ref()
                .is_some_and(|open| open.popup.id() == PopupId::Notifications),
            fullscreen: focused
                .and_then(|name| desk.output(name))
                .is_some_and(|output| output.fullscreen_shown),
        }
    }

    /// The helper's model changed: the toasts follow it (see [`Toasts::model_changed`]).
    pub(crate) fn panel_toasts_model_changed(&mut self) {
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        if ui.toasts.is_empty() {
            ui.toasts.stale = panel.core.model.domain(Domain::Notifications).stale;
            return;
        }
        let (gone, changed) = ui.toasts.model_changed(&panel.core.model, &ui.world);
        for id in gone {
            panel.host.close(id);
            ui.forget(id);
        }
        for id in changed {
            ui.bump(&mut panel.host, id);
        }
    }

    /// Brings the toasts' surfaces up to date (every `panel_apply`): the suppressed hide, those
    /// whose time is up hide, those under the pointer stop their time, and the rest are placed
    /// on the focused output, the new ones opened.
    pub(crate) fn panel_toasts_sync(&mut self) {
        if self.panel.ui.toasts.is_empty() {
            return;
        }
        let now: Duration = self.clock.now().into();
        let gate = self.panel_toast_gate();
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        if gate.suppressed() || !panel.enabled {
            for id in ui.toasts.clear() {
                panel.host.close(id);
                ui.forget(id);
            }
            return;
        }

        // Time up; the pointer on a toast stops its time.
        let mut closing = Vec::new();
        let mut bumps = Vec::new();
        ui.toasts.list.retain_mut(|toast| {
            let hovered = toast
                .surface
                .and_then(|id| panel.host.state(id))
                .is_some_and(|state| state.hover.is_some());
            if hovered && toast.timer.running() {
                toast.timer.pause(now);
                bumps.extend(toast.surface);
            } else if !hovered && !toast.timer.running() {
                toast.timer.resume(now);
                bumps.extend(toast.surface);
            }
            if toast.timer.expired(now) {
                closing.extend(toast.surface);
                return false;
            }
            true
        });

        // On the focused output (03 C30).
        let output = ui
            .world
            .desk
            .focused_output
            .clone()
            .or_else(|| ui.world.desk.outputs.first().map(|output| output.name.clone()));
        let (opened, gone) = ui.toasts.place(
            &mut panel.host,
            &mut self.decorations,
            &ui.world,
            output.as_deref(),
            now,
        );
        for id in closing.into_iter().chain(gone) {
            panel.host.close(id);
            ui.forget(id);
        }
        for id in opened {
            ui.surfaces.insert(id, UiSurface::Toast);
        }
        for id in bumps {
            ui.bump(&mut panel.host, id);
        }
    }

    /// What input did to `widget` of toast surface `surface` (03 §6.6.4): an action or a
    /// clickable card invokes and the toast hides; the close button or a middle click hides it
    /// (it stays in the history); a link opens.
    pub(crate) fn panel_toast_event(&mut self, surface: ShellId, widget: WidgetId, how: PanelActivation) {
        let stale = self.panel.core.model.domain(Domain::Notifications).stale;
        let Some(card) = self.panel.ui.toasts.of_surface(surface).map(|toast| toast.card.clone()) else {
            return;
        };
        let Some(part) = card.part_of(widget) else {
            return;
        };
        let intents = match click(&card, &part, how, stale) {
            Some(CardClick::Invoke(key)) => {
                self.panel_hide_toast(card.id);
                vec![Intent::NotifInvoke { id: card.id, key }]
            }
            Some(CardClick::Open(url)) => vec![Intent::OpenUrl(url)],
            Some(CardClick::Dismiss) => {
                self.panel_hide_toast(card.id);
                Vec::new()
            }
            None => Vec::new(),
        };
        self.panel_apply_intents(intents, None);
    }

    /// Hides notification `id`'s toast.
    fn panel_hide_toast(&mut self, id: NotifId) {
        let panel = &mut self.panel;
        if let Some(surface) = panel.ui.toasts.hide(id) {
            panel.host.close(surface);
            panel.ui.forget(surface);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        decor::{Decorations, DecorationsConfig},
        panel::{config::PanelConfig, fixtures, host::OutputView, theme::PanelTheme},
    };

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn toast_pauses_on_hover_and_runs_out_after_its_time_shown() {
        let start = Duration::from_secs(100);
        let mut timer = ToastTimer::start(Some(4 * S), start);
        assert!(timer.running() && !timer.expired(start + 3 * S));
        assert_eq!(timer.expiry(), Some(start + 4 * S));
        assert_eq!(timer.fraction(start + 2 * S), 0.5);
        // Hovered for 10 s after 1 s: the time stands.
        timer.pause(start + S);
        assert!(!timer.running());
        assert_eq!(timer.remaining(start + 11 * S), Some(3 * S));
        assert_eq!(timer.expiry(), None);
        assert_eq!(timer.next_change(start + 5 * S, 372), None, "nothing to repaint");
        // Left: the 3 s left run from then on.
        timer.resume(start + 11 * S);
        assert_eq!(timer.expiry(), Some(start + 14 * S));
        assert!(!timer.expired(start + 13 * S) && timer.expired(start + 14 * S));
        // Resuming twice changes nothing; nor does pausing twice.
        timer.resume(start + 12 * S);
        assert_eq!(timer.expiry(), Some(start + 14 * S));
        timer.pause(start + 12 * S);
        timer.pause(start + 13 * S);
        assert_eq!(timer.remaining(start + 20 * S), Some(2 * S));

        // Critical: no time, no line, never out.
        let critical = ToastTimer::start(None, start);
        assert_eq!(critical.fraction(start + 1000 * S), 1.0);
        assert!(!critical.expired(start + 1000 * S));
        assert_eq!(critical.next_change(start, 372), None);
    }

    #[test]
    fn line_repaint_schedule_follows_the_pixels_drawn() {
        // A 4 s toast with a 372 px line: a repaint per pixel the line loses, each at the instant
        // the drawn width changes, and the last at its end.
        let width = 372;
        let start = Duration::from_secs(7);
        let timer = ToastTimer::start(Some(4 * S), start);
        let drawn = |at: Duration| progress_fill(width, timer.fraction(at));
        let mut now = start;
        let mut steps = 0;
        while let Some(next) = timer.next_change(now, width) {
            assert!(next > now, "time moves on");
            if next == timer.expiry().unwrap() && drawn(now) == 0 {
                // The line is gone a moment before the time: the last look is at its end.
                now = next;
                break;
            }
            // The width changes exactly there, not a nanosecond before.
            assert_ne!(drawn(next), drawn(now));
            assert_eq!(drawn(next - Duration::from_nanos(1)), drawn(now));
            now = next;
            steps += 1;
            assert!(steps <= width, "no more repaints than pixels");
        }
        assert_eq!(steps, width, "one per pixel");
        assert_eq!(drawn(now), 0);
        assert!(timer.expired(now));
        // Past its end it asks to be looked at at once (and hides).
        assert_eq!(timer.next_change(start + 5 * S, width), Some(start + 5 * S));
    }

    /// A card of the fixture's notification `index` as notification `id`.
    fn card(index: usize, id: u32) -> Arc<Card> {
        let mut notification = fixtures::notifications()[index].clone();
        notification.id = NotifId(id);
        Arc::new(Card::new(&notification, &fixtures::model(), &fixtures::desk()))
    }

    #[test]
    fn stack_cap_hides_oldest() {
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        world.desk = fixtures::desk();
        let mut deco = Decorations::new(&DecorationsConfig::default());
        let mut host = ShellHost::new();
        host.set_output(fixtures::OUTPUT, (1280, 720).into(), 1.0, OutputView::default());
        host.open(SurfaceSpec::bar(fixtures::OUTPUT), Duration::ZERO);
        let mut toasts = Toasts::default();
        // Ten of the fixture's notification with two actions: far more than 3/4 of 720 px.
        for id in 1..=10 {
            toasts.arrive(card(3, id), Some(4 * S), Duration::ZERO);
        }
        let (opened, gone) = toasts.place(&mut host, &mut deco, &world, Some(fixtures::OUTPUT), Duration::ZERO);
        assert!(gone.is_empty(), "none had a surface yet");
        let shown: Vec<u32> = toasts.iter().map(|toast| toast.card.id.0).collect();
        assert!(shown.len() < 10 && !shown.is_empty(), "{shown:?}");
        // The newest stay, the oldest went.
        assert_eq!(shown, ((11 - shown.len() as u32)..=10).collect::<Vec<_>>());
        assert_eq!(opened.len(), shown.len());
        // They end below a quarter of the output's height, at its right.
        let origins: Vec<Point<i32, Logical>> = toasts
            .iter()
            .map(
                |toast| match host.spec(toast.surface.unwrap()).map(|spec| spec.place.clone()) {
                    Some(Place::Fixed(at)) => at,
                    other => panic!("{other:?}"),
                },
            )
            .collect();
        assert!(
            origins.iter().all(|at| at.y >= 180 && at.x == 1280 - 10 - TOAST_WIDTH),
            "{origins:?}"
        );
        // A newer one arrives: the oldest shown gives way, and the others move up.
        toasts.arrive(card(3, 11), Some(4 * S), Duration::ZERO);
        let (opened, gone) = toasts.place(&mut host, &mut deco, &world, Some(fixtures::OUTPUT), S);
        assert_eq!((opened.len(), gone.len()), (1, 1));
        assert!(!toasts.shows(NotifId(11 - shown.len() as u32)));

        // The focus goes to an output that is not there: every surface closes.
        let (opened, gone) = toasts.place(&mut host, &mut deco, &world, Some("GONE-1"), S);
        assert!(opened.is_empty() && gone.len() == shown.len());
    }

    #[test]
    fn a_replaced_notification_starts_its_toast_again() {
        let mut toasts = Toasts::default();
        assert_eq!(toasts.arrive(card(4, 1), Some(4 * S), Duration::ZERO), None);
        let first = toasts.iter().next().unwrap().timer;
        assert_eq!(toasts.arrive(card(4, 1), Some(5 * S), 2 * S), None, "no surface yet");
        let again = toasts.iter().next().unwrap().timer;
        assert_ne!(first, again);
        assert_eq!(again.expiry(), Some(7 * S));
        assert_eq!(toasts.iter().count(), 1);
        assert_eq!(toasts.hide(NotifId(1)), None);
        assert!(toasts.is_empty());
    }

    /// The toasts are where the bar is: in the corner at its end, beside it, and a change of
    /// `[panel] position` moves the ones that show.
    #[test]
    fn toasts_follow_the_bar_to_its_edge() {
        let (w, h) = (1280, 720);
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        world.desk = fixtures::desk();
        let mut deco = Decorations::new(&DecorationsConfig::default());
        let mut host = ShellHost::new();
        host.set_output(fixtures::OUTPUT, (w, h).into(), 1.0, OutputView::default());
        host.open(SurfaceSpec::bar(fixtures::OUTPUT), Duration::ZERO);
        let mut toasts = Toasts::default();
        toasts.arrive(card(0, 1), Some(4 * S), Duration::ZERO);
        toasts.arrive(card(0, 2), Some(4 * S), Duration::ZERO);
        let bar = world.theme.bar_shape().reserved();

        // Oldest first: where each is, and how far it slid in from the right.
        let mut placed = |world: &World, host: &mut ShellHost, toasts: &mut Toasts| -> Vec<(Point<i32, Logical>, i32)> {
            toasts.place(host, &mut deco, world, Some(fixtures::OUTPUT), Duration::ZERO);
            toasts
                .iter()
                .map(|toast| {
                    let spec = host.spec(toast.surface.unwrap()).unwrap();
                    match spec.place.clone() {
                        Place::Fixed(at) => (at, spec.animation.unwrap().slide.0),
                        other => panic!("{other:?}"),
                    }
                })
                .collect()
        };
        let at = |x: i32, y: i32| Point::<i32, Logical>::from((x, y));

        // Along the bottom (the default): bottom right, above the bar, the newest lowest. The
        // cards are one notification's, so of one height.
        let [older, newer] = placed(&world, &mut host, &mut toasts)[..] else {
            panic!("two toasts");
        };
        let height = h - bar - 5 - newer.0.y;
        assert!(height > 0, "{newer:?}");
        assert_eq!(newer.0.x, w - 10 - TOAST_WIDTH);
        assert_eq!(older.0, at(newer.0.x, newer.0.y - 8 - height));
        assert_eq!((older.1, newer.1), (SLIDE, SLIDE));

        // Along the top: the same toasts move under the bar, the newest highest.
        world.theme.bar_edge = PanelPosition::Top;
        let [older, newer] = placed(&world, &mut host, &mut toasts)[..] else {
            panic!("two toasts");
        };
        assert_eq!(newer.0, at(w - 10 - TOAST_WIDTH, bar + 5));
        assert_eq!(older.0, at(w - 10 - TOAST_WIDTH, bar + 5 + height + 8));

        // Along the left: bottom left, right of the bar; one that arrives now slides in from
        // the left.
        world.theme.bar_edge = PanelPosition::Left;
        toasts.arrive(card(0, 3), Some(4 * S), Duration::ZERO);
        let [oldest, older, newest] = placed(&world, &mut host, &mut toasts)[..] else {
            panic!("three toasts");
        };
        assert_eq!(newest.0, at(bar + 10, h - 5 - height));
        assert_eq!(older.0, at(bar + 10, h - 5 - height - 8 - height));
        assert_eq!(oldest.0.x, bar + 10);
        assert_eq!(newest.1, -SLIDE);

        // Along the right: bottom right, left of the bar.
        world.theme.bar_edge = PanelPosition::Right;
        let newest = placed(&world, &mut host, &mut toasts)[2];
        assert_eq!(newest.0, at(w - bar - 10 - TOAST_WIDTH, h - 5 - height));
    }
}
