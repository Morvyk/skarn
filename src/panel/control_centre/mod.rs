//! The control centre (03 §6.8, UX §8, C20): the button on the bar and its popup, one card each for
//! the clock ([`clock_card`]), the weather ([`weather`]), the media players ([`media`]) and the
//! system monitor ([`monitor`]), and one for the devices with a battery ([`batteries`]) while
//! there are any. 560 wide and 707 tall, taller by the batteries' card (clamped to the room
//! above the bar, where it scrolls). The power button of its clock card opens the power grid
//! ([`super::power_grid`]), which this component provides too.
//!
//! ```text
//! ┌ clock card 536×160 ───────────────────────────────[⏻]┐
//! ├ weather card 536×240 (a bundled SVG behind it) ───────┤
//! ├ media 263×263 ──────────┬ monitor 263×263 ────────────┤
//! ├ batteries 536 × a row per device (none: no card) ─────┤
//! └─────────────────────────┴───────────────────────────────┘
//! ```
//!
//! # What it keeps fresh
//!
//! While the popup is open the helper samples the system's stats, keeps the weather fresh and
//! polls the players' positions ([`Component::watch`]); closed, all three rest. What the cards
//! draw of the helper's model is copied into [`Views`] when the domains change, never read from
//! the model in a layout.
//!
//! # Time
//!
//! The clock card's ring and the seek slider move with the wall time, so the popup asks for the
//! seconds ([`PanelPopup::wall_wants`]) and for a frame exactly when the ring's drawn arc next
//! changes ([`PanelPopup::next_change`]); a layout takes the time of its own frame from the last
//! wall time and the monotonic clock since. Nothing of this runs while the popup is closed.

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{Battery, MprisCmd, PlayerId, PowerCaps, Req, Service, Stats, WatchSet, Weather},
};
use smithay::utils::{Logical, Size};

use super::{
    bar::{self, BarItem, Slot, SlotPlace, CONTROL_CENTRE_WIDTH},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{model::PanelModel, ControlKey, ControlValue, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton, WallWants},
    power_grid::PowerGridPopup,
    strings,
    theme::PanelText,
};
use crate::ui::{
    kit::{
        layout::LayoutCx,
        measure::TextMeasure,
        rect,
        time::AnimState,
        widget_id,
        widgets::{
            row::{ButtonContent, Label},
            scroll_view,
            slider::{slider_value, SliderSpec},
            tabs::tab_id,
            Ctx,
        },
        Frame, WidgetId,
    },
    Activation,
};

pub mod batteries;
pub mod clock_card;
pub mod media;
pub mod monitor;
#[cfg(test)]
mod tests;
pub mod weather;

use self::{media::PlayerView, monitor::Dial};

/// The popup's width, the margin round its cards, the gap between them and its height without
/// the batteries' card (03 §6.8.1): 12 + 160 + 10 + 240 + 10 + 263 + 12. [`height`] is the height
/// with it.
pub const WIDTH: i32 = 560;
const MARGIN: i32 = 12;
const CARD_GAP: i32 = 10;
pub const INNER: i32 = WIDTH - 2 * MARGIN;
pub const CLOCK_H: i32 = 160;
pub const HEIGHT: i32 = MARGIN + CLOCK_H + CARD_GAP + weather::CARD_H + CARD_GAP + media::CARD + MARGIN;

/// The popup's height with `batteries` devices listed: [`HEIGHT`], and the batteries' card with
/// its gap below the media and monitor cards when there is one.
pub fn height(batteries: usize) -> i32 {
    match batteries::height(batteries) {
        0 => HEIGHT,
        card => HEIGHT + CARD_GAP + card,
    }
}

/// The button's widget and its glyph (`nf-md-tune`).
pub const CONTROL_CENTRE: WidgetId = widget_id("bar/control-centre");
const GLYPH: &str = "\u{f062e}";
/// The popup's background and its scroll view.
const BACKGROUND: WidgetId = widget_id("control-centre/background");
const SCROLL: WidgetId = widget_id("control-centre/scroll");

// ---- what the cards draw ------------------------------------------------------------------

/// What the popup draws of the helper's model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Views {
    pub weather: Option<Weather>,
    pub stats: Option<Stats>,
    /// The players in tab order ([`media::ordered`]).
    pub players: Vec<PlayerView>,
    /// The devices with a battery, in the helper's order.
    pub batteries: Vec<Battery>,
}

impl Views {
    fn of(model: &PanelModel) -> Views {
        Views {
            weather: model.weather().cloned(),
            stats: model.stats().cloned(),
            players: media::views(model),
            batteries: model.batteries().map(|batteries| batteries.devices.clone()).unwrap_or_default(),
        }
    }

    /// Whether `changed` holds a domain the cards draw.
    fn drawn_in(changed: DomainSet) -> bool {
        changed.intersects(DomainSet::WEATHER | DomainSet::STATS | DomainSet::PLAYERS | DomainSet::BATTERIES)
    }
}

/// What a widget of the popup is, as last laid out: what an activation names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Part {
    Power,
    Tab(PlayerId),
    /// The seek slider of a player, and its width.
    Seek(PlayerId, i32),
    Shuffle,
    Previous,
    PlayPause,
    Next,
    Loop,
    /// The weather's hourly row: its chips and how wide its viewport is.
    Hours {
        count: usize,
        view: i32,
    },
    Dial(Dial),
}

/// Where a layout draws: the frame, the widget context, the component's view of the world, the
/// text measure, the tweens, the widgets it lays out, and the time of this layout (monotonic, and
/// the wall clock at it in Unix milliseconds).
pub(super) struct Draw<'a, 'f, 'm> {
    pub frame: &'f mut Frame,
    pub ctx: Ctx<'a>,
    pub cx: &'a Cx<'a>,
    pub measure: &'f mut TextMeasure<'m>,
    pub anim: &'f mut AnimState,
    pub parts: &'f mut BTreeMap<WidgetId, Part>,
    pub now: Duration,
    pub unix_ms: i64,
    pub scale: f64,
}

// ---- the button ---------------------------------------------------------------------------

/// The control centre's button on the bar, and what it opens (see the module documentation).
#[derive(Debug, Default)]
pub struct ControlCentre {
    views: Arc<Views>,
    /// What logind allows, for the power grid.
    power: Option<PowerCaps>,
    /// Whether the popup is open: it says so as it opens and closes ([`Component::watch`]).
    open: Rc<Cell<bool>>,
}

impl Component for ControlCentre {
    fn slot(&self) -> Slot {
        Slot::ControlCentre
    }

    fn bar_item(&self, _cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        Some(BarItem::Fixed(CONTROL_CENTRE_WIDTH))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let glyph = Label::new(GLYPH, cx.theme.font(PanelText::Glyph));
        let open = cx.open == Some(CONTROL_CENTRE);
        bar::button(
            paint,
            CONTROL_CENTRE,
            place.rect,
            &ButtonContent::Glyph(glyph),
            open,
            true,
        );
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        vec![AnchorSpec::widget("control-centre", CONTROL_CENTRE).state(AnchorState {
            open: cx.open == Some(CONTROL_CENTRE),
            ..AnchorState::default()
        })]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == CONTROL_CENTRE
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::ControlCentre,
                output: cx.output.to_owned(),
            }],
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, _cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        Some(strings::CONTROL_CENTRE.to_owned())
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if Views::drawn_in(world.changed) {
            let views = Views::of(model);
            if *self.views != views {
                self.views = Arc::new(views);
            }
        }
        if world.changed.contains(DomainSet::POWER) {
            self.power = model.power_caps().copied();
        }
        // Nothing of the button depends on any of it.
        false
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        match id {
            PopupId::ControlCentre => {
                self.open.set(true);
                Some(Box::new(ControlCentrePopup::new(self.views.clone(), self.open.clone())))
            }
            PopupId::PowerGrid => Some(Box::new(PowerGridPopup::new(self.power))),
            _ => None,
        }
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::ControlCentre).then_some(CONTROL_CENTRE)
    }

    fn watch(&self) -> WatchSet {
        if self.open.get() {
            WatchSet::STATS | WatchSet::WEATHER | WatchSet::PLAYER_POSITIONS
        } else {
            WatchSet::empty()
        }
    }
}

// ---- the popup ----------------------------------------------------------------------------

/// The popup (see the module documentation).
#[derive(Debug)]
pub struct ControlCentrePopup {
    views: Arc<Views>,
    open: Rc<Cell<bool>>,
    /// The player whose tab the user clicked ([`media::selected`]).
    pick: Option<PlayerId>,
    /// How far the weather's hourly row is scrolled, in logical pixels.
    hours: i32,
    /// The widgets as last laid out: what an activation names.
    parts: RefCell<BTreeMap<WidgetId, Part>>,
    /// The dials' arcs and the seek knob's growth (a layout takes `&self`).
    anim: RefCell<AnimState>,
    /// The scale and the time of the last layout, for [`PanelPopup::next_change`].
    scale: Cell<f64>,
    base: Cell<(Duration, i64)>,
    /// The player whose seek slider is being dragged.
    seeking: Option<PlayerId>,
}

impl ControlCentrePopup {
    fn new(views: Arc<Views>, open: Rc<Cell<bool>>) -> ControlCentrePopup {
        ControlCentrePopup {
            views,
            open,
            pick: None,
            hours: 0,
            parts: RefCell::default(),
            anim: RefCell::default(),
            scale: Cell::new(1.0),
            base: Cell::new((Duration::ZERO, 0)),
            seeking: None,
        }
    }

    /// The index of the player the media card shows.
    fn current(&self) -> Option<usize> {
        let players = &self.views.players;
        let order: Vec<PlayerId> = players.iter().map(|player| player.id).collect();
        media::selected(
            &order,
            |id| players.iter().any(|player| player.id == id && player.playing()),
            self.pick,
        )
    }

    /// The player the media card shows.
    fn player(&self) -> Option<&PlayerView> {
        self.current().and_then(|index| self.views.players.get(index))
    }

    /// The time this layout is for: `cx`'s wall time moved on by the monotonic time since it.
    fn unix_ms(cx: &Cx<'_>, now: Duration) -> i64 {
        cx.now
            .unix_ms
            .saturating_add(now.saturating_sub(cx.now.mono).as_millis() as i64)
    }
}

impl PanelPopup for ControlCentrePopup {
    fn id(&self) -> PopupId {
        PopupId::ControlCentre
    }

    fn size(&self, _cx: &Cx<'_>, _lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        (WIDTH, height(self.views.batteries.len())).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        frame.fill((BACKGROUND, 0), frame.bounds(), cx.theme.popup, [8.0; 4]);
        let unix_ms = Self::unix_ms(cx, lcx.now);
        self.scale.set(lcx.scale);
        self.base.set((lcx.now, unix_ms));
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        let (now, scale) = (lcx.now, lcx.scale);
        let measure = &mut *lcx.measure;
        let mut parts = self.parts.borrow_mut();
        parts.clear();
        let mut anim = self.anim.borrow_mut();
        let current = self.current();
        let mut content = |frame: &mut Frame, top: i32| {
            let mut d = Draw {
                frame,
                ctx,
                cx,
                measure,
                anim: &mut anim,
                parts: &mut parts,
                now,
                unix_ms,
                scale,
            };
            let x = MARGIN;
            let mut y = top + MARGIN;
            clock_card::draw(&mut d, rect(x, y, INNER, CLOCK_H));
            y += CLOCK_H + CARD_GAP;
            weather::draw(
                &mut d,
                rect(x, y, INNER, weather::CARD_H),
                self.views.weather.as_ref(),
                self.hours,
            );
            y += weather::CARD_H + CARD_GAP;
            media::draw(
                &mut d,
                rect(x, y, media::CARD, media::CARD),
                &self.views.players,
                current,
            );
            monitor::draw(
                &mut d,
                rect(x + media::CARD + CARD_GAP, y, monitor::CARD, monitor::CARD),
                self.views.stats.as_ref(),
            );
            y += media::CARD + CARD_GAP;
            let listed = &self.views.batteries;
            batteries::draw(&mut d, rect(x, y, INNER, batteries::height(listed.len())), listed);
        };
        let wanted = height(self.views.batteries.len());
        if size.h >= wanted {
            content(&mut frame, 0);
        } else {
            // Shorter than the cards need: the whole card scrolls.
            let viewport = frame.bounds();
            scroll_view(&mut frame, &ctx, SCROLL, viewport, wanted, content);
        }
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let Some(part) = self.parts.borrow().get(&widget).copied() else {
            return Vec::new();
        };
        let pressed = matches!(
            how,
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } | PanelActivation::Key(Activation::Enter | Activation::Space)
        );
        let player = self.player().cloned();
        match (part, how) {
            (Part::Power, _) if pressed => vec![Intent::TogglePopup {
                id: PopupId::PowerGrid,
                output: cx.output.to_owned(),
            }],
            (Part::Tab(id), _) if pressed => {
                self.pick = Some(id);
                Vec::new()
            }
            (Part::Hours { count, view }, PanelActivation::Wheel { dx, dy, v120 }) => {
                let along = if dx != 0.0 { dx } else { dy };
                let delta = match v120 {
                    Some(steps) if dx == 0.0 => (f64::from(steps) / 120.0 * f64::from(weather::NOTCH)).round() as i32,
                    _ => along.round() as i32,
                };
                self.hours = (self.hours + delta).clamp(0, weather::max_offset(count, view));
                Vec::new()
            }
            (Part::Seek(id, width), PanelActivation::DragStart { x, .. } | PanelActivation::DragMove { x, .. }) => {
                let Some(length) = self
                    .views
                    .players
                    .iter()
                    .find(|player| player.id == id)
                    .and_then(|player| player.length_us)
                    .filter(|length| *length > 0)
                else {
                    return Vec::new();
                };
                let value = slider_value(rect(0, 0, width, media::SEEK_H), &SliderSpec::new(0.0), x);
                self.seeking = Some(id);
                vec![Intent::SetControl {
                    key: ControlKey::Seek(id),
                    value: ControlValue::SeekUs(media::seek_target(value, length)),
                }]
            }
            (Part::Seek(id, _), PanelActivation::DragEnd) => {
                self.seeking = None;
                vec![Intent::ReleaseControl(ControlKey::Seek(id))]
            }
            (Part::PlayPause, _) if pressed => player
                .map(|player| media::command(&player, MprisCmd::PlayPause))
                .into_iter()
                .collect(),
            (Part::Previous, _) if pressed => player
                .map(|player| media::command(&player, MprisCmd::Previous))
                .into_iter()
                .collect(),
            (Part::Next, _) if pressed => player
                .map(|player| media::command(&player, MprisCmd::Next))
                .into_iter()
                .collect(),
            (Part::Shuffle, _) if pressed => player
                .and_then(|player| {
                    let on = player.shuffle?;
                    Some(media::command(&player, MprisCmd::SetShuffle(!on)))
                })
                .into_iter()
                .collect(),
            (Part::Loop, _) if pressed => player
                .and_then(|player| {
                    let status = player.loop_status?;
                    Some(media::command(&player, MprisCmd::SetLoop(media::loop_next(status))))
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !Views::drawn_in(world.changed) {
            return false;
        }
        let views = Views::of(model);
        if *self.views == views {
            return false;
        }
        self.views = Arc::new(views);
        true
    }

    fn wall_changed(&mut self, _world: &World) -> bool {
        // The minute, the ring and the captions: laid out again at every tick.
        true
    }

    fn wall_wants(&self, _cx: &Cx<'_>) -> WallWants {
        WallWants {
            seconds: true,
            at_unix_ms: None,
        }
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        // The ring's drawn arc moves in half physical pixels; the seek knob and the captions
        // move more slowly than that and are laid out at the same frames.
        let (base_mono, base_unix) = self.base.get();
        let unix = base_unix.saturating_add(now.saturating_sub(base_mono).as_millis() as i64);
        let ring = clock_card::ring_next_change(clock_card::ms_in_minute(unix), self.scale.get());
        Some(now + ring)
    }

    fn opened(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        // Data the helper could not refresh is asked for again as the card opens.
        let stale =
            self.views.weather.as_ref().is_some_and(|weather| {
                weather.stale || weather.state == skarn_panel_proto::panel::WeatherState::Failed
            });
        if stale {
            vec![Intent::Helper {
                body: Req::WeatherRefresh,
                target: ReplyTarget::None,
            }]
        } else {
            Vec::new()
        }
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.open.set(false);
        // A drag cut short by the popup closing lets go of its control.
        self.seeking
            .take()
            .map(|id| Intent::ReleaseControl(ControlKey::Seek(id)))
            .into_iter()
            .collect()
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![
            AnchorSpec::surface("control-centre"),
            AnchorSpec::widget("control-centre:power", clock_card::POWER),
        ];
        // The polkit line (only while another program is the agent).
        if let Some(line) = cx.world.handled_elsewhere(Service::Polkit) {
            anchors.push(
                AnchorSpec::widget("control-centre:polkit", clock_card::POLKIT).label(strings::polkit_elsewhere(line)),
            );
        }
        // The clock card.
        if !cx.now.provisional {
            let time = cx.now.local();
            let date = super::clock::local_date(&cx.now);
            anchors.push(
                AnchorSpec::widget("control-centre:clock", clock_card::TIME).label(time.format("%H:%M").to_string()),
            );
            anchors.push(
                AnchorSpec::widget("control-centre:date", clock_card::PRETTY).label(clock_card::pretty_date(date)),
            );
        }
        // The weather card.
        let weather = self.views.weather.as_ref();
        let state = weather::state(weather);
        let summary = match &state {
            weather::State::Ok { current, .. } => format!(
                "{} {}",
                weather::degrees(current.temperature),
                strings::weather_condition(weather::Condition::of(current.code))
            ),
            weather::State::Loading => strings::WEATHER_LOADING.to_owned(),
            weather::State::NoPlace => strings::WEATHER_NO_PLACE.to_owned(),
            weather::State::Unavailable => strings::WEATHER_UNAVAILABLE.to_owned(),
        };
        anchors.push(
            AnchorSpec::widget("control-centre:weather", weather::CARD)
                .label(summary)
                .state(AnchorState {
                    stale: weather.is_some_and(|weather| weather.stale),
                    ..AnchorState::default()
                }),
        );
        if let weather::State::Ok { weather, current } = &state {
            anchors.push(
                AnchorSpec::widget("control-centre:weather:temperature", weather::TEMPERATURE)
                    .label(weather::degrees(current.temperature)),
            );
            anchors
                .push(AnchorSpec::widget("control-centre:weather:place", weather::PLACE).label(weather.place.clone()));
            for (n, hour) in weather::hours(weather).iter().enumerate() {
                anchors.push(
                    AnchorSpec::widget(format!("control-centre:weather:hour:{n}"), weather::chip_id(n)).label(format!(
                        "{} {}",
                        weather::local_hhmm(hour.unix_s, cx.now.utc_offset_s),
                        weather::degrees(hour.temperature)
                    )),
                );
            }
        }
        // The media card.
        let current = self.current();
        anchors.push(
            AnchorSpec::widget("control-centre:media", media::CARD_ID).label(
                current
                    .and_then(|index| self.views.players.get(index))
                    .map_or(strings::NOTHING_PLAYING, |player| player.identity.as_str()),
            ),
        );
        if self.views.players.len() >= 2 {
            for (index, player) in self.views.players.iter().enumerate() {
                anchors.push(
                    AnchorSpec::widget(format!("control-centre:tab:{index}"), tab_id(media::TABS, index))
                        .label(player.identity.clone())
                        .state(AnchorState {
                            selected: current == Some(index),
                            ..AnchorState::default()
                        }),
                );
            }
        }
        if let Some(player) = self.player() {
            let held = cx.world.controls.get(&ControlKey::Seek(player.id));
            let position = media::shown_position(player, held, cx.now.mono.as_micros() as u64);
            anchors.push(
                AnchorSpec::widget("control-centre:seek", media::SEEK)
                    .label(media::clock_text(position))
                    .state(AnchorState {
                        disabled: !player.seekable(),
                        ..AnchorState::default()
                    }),
            );
            anchors.push(AnchorSpec::widget("control-centre:title", media::TITLE).label(player.title.clone()));
            anchors.push(AnchorSpec::widget("control-centre:artist", media::ARTIST).label(player.artist.clone()));
            let play_label = if player.playing() { "Pause" } else { "Play" };
            anchors.push(AnchorSpec::widget("control-centre:play-pause", media::PLAY_PAUSE).label(play_label));
            anchors.push(AnchorSpec::widget("control-centre:previous", media::PREVIOUS));
            anchors.push(AnchorSpec::widget("control-centre:next", media::NEXT));
            // A player that does not expose shuffle or loop has neither button.
            if player.shuffle.is_some() {
                anchors.push(
                    AnchorSpec::widget("control-centre:shuffle", media::SHUFFLE).state(AnchorState {
                        selected: player.shuffle == Some(true),
                        ..AnchorState::default()
                    }),
                );
            }
            if let Some(status) = player.loop_status {
                anchors.push(
                    AnchorSpec::widget("control-centre:loop", media::LOOP)
                        .label(strings::loop_name(Some(status)))
                        .state(AnchorState {
                            selected: status != skarn_panel_proto::panel::LoopStatus::None,
                            ..AnchorState::default()
                        }),
                );
            }
        }
        // The dials.
        for (dial, reading) in monitor::readings(self.views.stats.as_ref()) {
            let label = match reading.percent {
                Some(percent) => strings::dial_percent(percent),
                None => strings::DIAL_NONE.to_owned(),
            };
            anchors
                .push(AnchorSpec::widget(format!("control-centre:dial:{}", dial.name()), dial.widget()).label(label));
        }
        // The batteries.
        let listed = &self.views.batteries;
        for (n, (battery, name)) in listed.iter().zip(batteries::names(listed)).enumerate() {
            anchors.push(
                AnchorSpec::widget(format!("control-centre:battery:{n}"), batteries::row_id(n))
                    .label(strings::battery_line(&name, battery.percent, battery.charging)),
            );
        }
        anchors
    }
}
