//! The power grid (03 §6.8.6, contract A19): a full-screen scrim with a grid of tiles in the
//! middle, Lock, Log out, Sleep, Hibernate (only when the machine can), Reboot and Shut down.
//!
//! It is a panel popup that covers its output, as the wallpaper picker is (L45), opened by the
//! control centre's power button and `panel-toggle power`. The tiles are focus stops, so the
//! arrows, Tab and Enter are the kit's: the arrows walk the grid by where the tiles are (the
//! second row of five is centred under the first), Enter or a click presses the tile, Escape or a
//! click on the scrim closes it.
//!
//! # Pressing
//!
//! Lock, Sleep and Hibernate act at once: Sleep and Hibernate lock the session first (the lock
//! screen is what a woken machine shows) and then ask logind. Log out, Reboot and Shut down are
//! **armed** by the first press (the tile turns `negative`, a line under the grid says what the
//! next press does) and act on a second press within three seconds; the arming lapses after that.
//! logind is asked with `interactive = false` (A19), so an action whose capability is `Challenge`
//! would need authentication nobody could give: its tile is disabled and says so, as it is for
//! `No` and `Na`.

use std::time::Duration;

use skarn_panel_proto::panel::{Can, PowerAction, PowerCaps, Req};
use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Size},
};

use super::{
    component::{Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{model::PanelModel, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton, Place},
    strings,
    theme::PanelText,
};
use crate::{
    decor::Rgba,
    lock::{LockReason, LockStart},
    state::Skarn,
    ui::{
        kit::{
            layout::LayoutCx,
            rect,
            shape::{Paint, Shape},
            widget_id, Align, Font, Frame, Rect, WidgetId,
        },
        Activation,
    },
};

/// A tile's size and the gap between tiles (03 §6.8.6), and its corner radius.
pub const TILE: i32 = 150;
pub const GAP: i32 = 24;
const RADIUS: f32 = 12.0;
/// The tiles in a full row.
const COLUMNS: usize = 3;
/// The tile's border while marked, and the room its texts keep.
const BORDER: f32 = 2.0;
/// How long a press stays armed.
pub const ARMED_FOR: Duration = Duration::from_secs(3);
/// The scrim over the desktop: black at 60 %.
const SCRIM: Rgba = Rgba::rgba(0, 0, 0, 153);
/// An armed tile: `negative` at 45 %.
const ARMED_ALPHA: u8 = 115;
const NONE: Rgba = Rgba::rgba(0, 0, 0, 0);

const SCRIM_ID: WidgetId = widget_id("power-grid/scrim");
const ARMED_LINE: WidgetId = widget_id("power-grid/armed");
const HINT_LINE: WidgetId = widget_id("power-grid/hint");

/// What a tile does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PowerChoice {
    Lock,
    LogOut,
    Sleep,
    Hibernate,
    Reboot,
    PowerOff,
}

impl PowerChoice {
    /// The tiles in their order.
    pub const ALL: [PowerChoice; 6] = [
        PowerChoice::Lock,
        PowerChoice::LogOut,
        PowerChoice::Sleep,
        PowerChoice::Hibernate,
        PowerChoice::Reboot,
        PowerChoice::PowerOff,
    ];

    /// The name of its anchor (`power:lock`).
    pub fn name(self) -> &'static str {
        match self {
            PowerChoice::Lock => "lock",
            PowerChoice::LogOut => "log-out",
            PowerChoice::Sleep => "sleep",
            PowerChoice::Hibernate => "hibernate",
            PowerChoice::Reboot => "reboot",
            PowerChoice::PowerOff => "shut-down",
        }
    }

    /// Its tile's widget.
    pub fn widget(self) -> WidgetId {
        match self {
            PowerChoice::Lock => widget_id("power-grid/lock"),
            PowerChoice::LogOut => widget_id("power-grid/log-out"),
            PowerChoice::Sleep => widget_id("power-grid/sleep"),
            PowerChoice::Hibernate => widget_id("power-grid/hibernate"),
            PowerChoice::Reboot => widget_id("power-grid/reboot"),
            PowerChoice::PowerOff => widget_id("power-grid/shut-down"),
        }
    }

    /// The Nerd Font glyph (`nf-md-lock`, `logout`, `sleep`, `harddisk`, `restart`, `power`).
    pub fn glyph(self) -> &'static str {
        match self {
            PowerChoice::Lock => "\u{f033e}",
            PowerChoice::LogOut => "\u{f0343}",
            PowerChoice::Sleep => "\u{f04b2}",
            PowerChoice::Hibernate => "\u{f02ca}",
            PowerChoice::Reboot => "\u{f0709}",
            PowerChoice::PowerOff => "\u{f0425}",
        }
    }

    /// Whether the first press only arms it.
    pub fn needs_arming(self) -> bool {
        matches!(self, PowerChoice::LogOut | PowerChoice::Reboot | PowerChoice::PowerOff)
    }

    /// The action of the helper it asks logind for, if it is one.
    fn helper_action(self) -> Option<PowerAction> {
        match self {
            PowerChoice::Sleep => Some(PowerAction::Suspend),
            PowerChoice::Hibernate => Some(PowerAction::Hibernate),
            PowerChoice::Reboot => Some(PowerAction::Reboot),
            PowerChoice::PowerOff => Some(PowerAction::PowerOff),
            PowerChoice::Lock | PowerChoice::LogOut => None,
        }
    }
}

/// Whether a tile works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Yes,
    /// logind would ask for authentication, which an `interactive = false` call cannot get (A19).
    NeedsAuth,
    /// The machine cannot, or logind did not say.
    No,
}

/// What `caps` (logind's answer, not known before the helper's first) allow of `choice`. Locking
/// and logging out are Skarn's own and always work.
pub fn access(choice: PowerChoice, caps: Option<&PowerCaps>) -> Access {
    let can = match choice {
        PowerChoice::Lock | PowerChoice::LogOut => return Access::Yes,
        PowerChoice::Sleep => caps.map(|caps| caps.suspend),
        PowerChoice::Hibernate => caps.map(|caps| caps.hibernate),
        PowerChoice::Reboot => caps.map(|caps| caps.reboot),
        PowerChoice::PowerOff => caps.map(|caps| caps.power_off),
    };
    match can {
        Some(Can::Yes) => Access::Yes,
        Some(Can::Challenge) => Access::NeedsAuth,
        Some(Can::No | Can::Na) | None => Access::No,
    }
}

/// The tiles the grid shows: all but Hibernate, which is there only when the machine can.
pub fn tiles(caps: Option<&PowerCaps>) -> Vec<PowerChoice> {
    PowerChoice::ALL
        .into_iter()
        .filter(|choice| *choice != PowerChoice::Hibernate || caps.is_some_and(|caps| caps.hibernate == Can::Yes))
        .collect()
}

/// The grid laid out in a host `size`: each tile's rectangle (three to a row, a short last row
/// centred), the line under the grid for an armed tile, and the hint under that. The block is
/// centred.
#[derive(Clone, Debug, PartialEq)]
pub struct Geometry {
    pub tiles: Vec<Rect>,
    pub armed: Rect,
    pub hint: Rect,
}

impl Geometry {
    pub fn new(count: usize, size: Size<i32, Logical>, armed_h: i32, hint_h: i32) -> Geometry {
        let rows = count.div_ceil(COLUMNS).max(1) as i32;
        let grid_h = rows * TILE + (rows - 1) * GAP;
        let block_h = grid_h + 20 + armed_h + 6 + hint_h;
        let top = (size.h - block_h) / 2;
        let full_w = COLUMNS as i32 * TILE + (COLUMNS as i32 - 1) * GAP;
        let left = (size.w - full_w) / 2;
        let tiles = (0..count)
            .map(|index| {
                let (row, column) = ((index / COLUMNS) as i32, (index % COLUMNS) as i32);
                let in_row = (count - row as usize * COLUMNS).min(COLUMNS) as i32;
                let row_w = in_row * TILE + (in_row - 1) * GAP;
                let x = left + (full_w - row_w) / 2 + column * (TILE + GAP);
                rect(x, top + row * (TILE + GAP), TILE, TILE)
            })
            .collect();
        let under = top + grid_h + 20;
        Geometry {
            tiles,
            armed: rect(left, under, full_w, armed_h),
            hint: rect(left, under + armed_h + 6, full_w, hint_h),
        }
    }
}

// ---- the popup ----------------------------------------------------------------------------

/// The grid (see the module documentation).
#[derive(Debug)]
pub struct PowerGridPopup {
    caps: Option<PowerCaps>,
    /// The armed tile and when it was pressed.
    armed: Option<(PowerChoice, Duration)>,
}

impl PowerGridPopup {
    pub fn new(caps: Option<PowerCaps>) -> PowerGridPopup {
        PowerGridPopup { caps, armed: None }
    }

    /// The tile armed at `now`: what was pressed within [`ARMED_FOR`].
    pub fn armed_at(&self, now: Duration) -> Option<PowerChoice> {
        self.armed
            .filter(|(_, since)| now.saturating_sub(*since) < ARMED_FOR)
            .map(|(choice, _)| choice)
    }

    /// `choice` pressed at `now`: what should happen. A tile that does not work does nothing; one
    /// that needs arming is armed, or acts when it was armed by the press before; the rest act.
    pub fn press(&mut self, choice: PowerChoice, now: Duration) -> Vec<Intent> {
        if access(choice, self.caps.as_ref()) != Access::Yes || !tiles(self.caps.as_ref()).contains(&choice) {
            return Vec::new();
        }
        if choice.needs_arming() {
            if self.armed_at(now) != Some(choice) {
                self.armed = Some((choice, now));
                return Vec::new();
            }
            self.armed = None;
        }
        let act = match choice {
            PowerChoice::Lock => Intent::Lock { then: None },
            PowerChoice::LogOut => Intent::Action(skarn_ipc::Action::EXIT),
            PowerChoice::Sleep | PowerChoice::Hibernate => Intent::Lock {
                then: choice.helper_action(),
            },
            PowerChoice::Reboot | PowerChoice::PowerOff => Intent::Helper {
                body: Req::Power {
                    action: choice.helper_action().unwrap_or(PowerAction::Suspend),
                },
                target: ReplyTarget::None,
            },
        };
        vec![Intent::ClosePopup, act]
    }

    fn choice_of(widget: WidgetId) -> Option<PowerChoice> {
        PowerChoice::ALL.into_iter().find(|choice| choice.widget() == widget)
    }
}

impl PanelPopup for PowerGridPopup {
    fn id(&self) -> PopupId {
        PopupId::PowerGrid
    }

    fn size(&self, _cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        lcx.host
    }

    fn place(&self) -> Option<Place> {
        Some(Place::Cover)
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = cx.theme;
        let mut frame = Frame::new(size);
        frame.fill((SCRIM_ID, 0), frame.bounds(), SCRIM, [0.0; 4]);
        frame.hit(SCRIM_ID, frame.bounds(), CursorIcon::Default);

        let body = theme.font(PanelText::Body);
        let caption = theme.font(PanelText::Caption);
        let strong = theme.font(PanelText::Strong);
        let line = |font: Font| (font.size * crate::ui::kit::LINE_HEIGHT_SCALE).ceil().max(1.0) as i32;
        let shown = tiles(self.caps.as_ref());
        let geometry = Geometry::new(shown.len(), size, line(body), line(caption));
        let armed = self.armed_at(lcx.now);
        let big = Font {
            size: (theme.font_size * 44.0 / 13.0).round(),
            ..theme.font(PanelText::Glyph)
        };
        for (choice, at) in shown.iter().zip(&geometry.tiles) {
            let id = choice.widget();
            let access = access(*choice, self.caps.as_ref());
            let working = access == Access::Yes;
            let marked =
                working && (lcx.state.hover == Some(id) || (lcx.state.focus_visible && lcx.state.focused == Some(id)));
            let fill = if armed == Some(*choice) {
                theme.negative.with_alpha(ARMED_ALPHA)
            } else if marked {
                theme.card_active
            } else {
                theme.card
            };
            frame.fill((id, 0), *at, fill, [RADIUS; 4]);
            frame.shape(
                (id, 1),
                *at,
                Shape::Stroke {
                    radii: [RADIUS; 4],
                    width: BORDER,
                    paint: Paint::Solid(if marked { theme.accent } else { NONE }),
                },
            );
            let dim = if working { 1.0 } else { 0.4 };
            let colour = crate::ui::kit::faded(theme.text, dim);
            let glyph_h = line(big);
            frame.text(
                (id, 2),
                rect(at.loc.x, at.loc.y + 26, at.size.w, glyph_h),
                choice.glyph(),
                big,
                colour,
                Align::Centre,
            );
            frame.text(
                (id, 3),
                rect(at.loc.x, at.loc.y + 26 + glyph_h + 10, at.size.w, line(strong)),
                strings::power_label(*choice),
                strong,
                colour,
                Align::Centre,
            );
            frame.text(
                (id, 4),
                rect(
                    at.loc.x,
                    at.loc.y + at.size.h - 12 - line(caption),
                    at.size.w,
                    line(caption),
                ),
                if access == Access::NeedsAuth {
                    strings::NEEDS_AUTHENTICATION
                } else {
                    ""
                },
                caption,
                theme.subtext,
                Align::Centre,
            );
            // A tile that does not work still takes the click, so it does not fall through to
            // the scrim and close the grid.
            if working {
                frame.hit(id, *at, CursorIcon::Pointer);
                frame.stop(id, *at);
            } else {
                frame.hit(id, *at, CursorIcon::NotAllowed);
            }
        }
        // What the next press of the armed tile does: the same line in every state, transparent
        // unless a tile is armed (the title's font keeps its height).
        let phrase = strings::power_armed(armed.unwrap_or(PowerChoice::Reboot));
        frame.text(
            (ARMED_LINE, 0),
            geometry.armed,
            &phrase,
            body,
            if armed.is_some() { theme.negative } else { NONE },
            Align::Centre,
        );
        frame.text(
            (HINT_LINE, 0),
            geometry.hint,
            strings::POWER_HINT,
            caption,
            theme.subtext,
            Align::Centre,
        );
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let pressed = matches!(
            how,
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } | PanelActivation::Key(Activation::Enter | Activation::Space)
        );
        if !pressed {
            return Vec::new();
        }
        if widget == SCRIM_ID {
            return vec![Intent::ClosePopup];
        }
        match Self::choice_of(widget) {
            Some(choice) => self.press(choice, cx.now.mono),
            None => Vec::new(),
        }
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !world.changed.contains(skarn_panel_proto::common::DomainSet::POWER) {
            return false;
        }
        let caps = model.power_caps().copied();
        let changed = caps != self.caps;
        self.caps = caps;
        changed
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        // The arming lapses: the tile is drawn as it was again.
        self.armed
            .map(|(_, since)| since + ARMED_FOR)
            .filter(|lapse| *lapse > now)
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let armed = self.armed_at(cx.now.mono);
        let mut anchors = vec![AnchorSpec::surface("power-grid")];
        for choice in tiles(self.caps.as_ref()) {
            let access = access(choice, self.caps.as_ref());
            anchors.push(
                AnchorSpec::widget(format!("power:{}", choice.name()), choice.widget())
                    .label(strings::power_label(choice))
                    .state(AnchorState {
                        disabled: access != Access::Yes,
                        open: armed == Some(choice),
                        ..AnchorState::default()
                    }),
            );
        }
        anchors.push(AnchorSpec::widget("power-grid:hint", HINT_LINE).label(strings::POWER_HINT));
        if let Some(choice) = armed {
            anchors.push(AnchorSpec::widget("power-grid:armed", ARMED_LINE).label(strings::power_armed(choice)));
        }
        anchors
    }
}

// ---- the effects --------------------------------------------------------------------------

impl Skarn {
    /// [`Intent::Lock`]: the session locked with the panel's lock screen, then, for Sleep and
    /// Hibernate, logind asked to sleep. The sleep lock (CORE.5, CMP.14) makes the lock screen
    /// present before the machine goes down, so the request follows the lock at once. A lock
    /// skarn-auth refuses (contract A11: nothing could unlock the session) leaves it unlocked
    /// with a notification, and the machine awake.
    pub(crate) fn panel_lock_then(&mut self, then: Option<PowerAction>) {
        let reason = if then.is_some() {
            LockReason::Sleep
        } else {
            LockReason::PowerGrid
        };
        match self.lock_internal(reason) {
            LockStart::Locked | LockStart::Already => {
                if let Some(action) = then {
                    let body = Req::Power { action };
                    self.panel_apply_intents(
                        vec![Intent::Helper {
                            body,
                            target: ReplyTarget::None,
                        }],
                        None,
                    );
                }
            }
            LockStart::Refused => {}
        }
    }
}

// ---- the brightness action -----------------------------------------------------------------

impl Skarn {
    /// The `brightness` action: the backlight changed by the helper through logind (its power
    /// service, [`Req::Brightness`]). Without a backlight the helper only answers `Unavailable`,
    /// which nobody waits for; without the helper there is nothing to ask.
    pub(crate) fn panel_brightness_action(
        &mut self,
        change: skarn_ipc::action::VolumeChange,
    ) -> Result<(), super::control_centre::media::NoHelper> {
        use skarn_ipc::action::VolumeChange;
        use skarn_panel_proto::panel::BrightnessChange;
        if !self.panel.enabled || !self.panel.core.connected() {
            return Err(super::control_centre::media::NoHelper);
        }
        let change = match change {
            VolumeChange::Raise(n) => BrightnessChange::By(n as i8),
            VolumeChange::Lower(n) => BrightnessChange::By(-(n as i8)),
            VolumeChange::Set(n) => BrightnessChange::To(n),
        };
        let intent = Intent::Helper {
            body: Req::Brightness { change },
            target: ReplyTarget::None,
        };
        self.panel_apply_intents(vec![intent], None);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(hibernate: Can) -> PowerCaps {
        PowerCaps {
            suspend: Can::Yes,
            hibernate,
            reboot: Can::Yes,
            power_off: Can::Yes,
        }
    }

    const T0: Duration = Duration::from_secs(100);

    #[test]
    fn hibernate_tile_only_when_can() {
        let with = tiles(Some(&caps(Can::Yes)));
        assert_eq!(with, PowerChoice::ALL);
        for can in [Can::No, Can::Na, Can::Challenge] {
            let without = tiles(Some(&caps(can)));
            assert_eq!(without.len(), 5, "{can:?}");
            assert!(!without.contains(&PowerChoice::Hibernate));
        }
        assert_eq!(tiles(None).len(), 5, "before logind has answered");

        // Six tiles are 3 + 3; five are 3 + 2 with the second row centred under the first.
        let size = Size::from((1280, 720));
        let six = Geometry::new(6, size, 17, 14);
        assert_eq!(six.tiles[0].loc.y, six.tiles[2].loc.y);
        assert_eq!(six.tiles[3].loc.x, six.tiles[0].loc.x);
        assert_eq!(six.tiles[5].loc.x, six.tiles[2].loc.x);
        let five = Geometry::new(5, size, 17, 14);
        let first_row = six.tiles[0].loc.x..six.tiles[2].loc.x + TILE;
        let second_row = five.tiles[3].loc.x..five.tiles[4].loc.x + TILE;
        assert_eq!(
            (first_row.start + first_row.end) / 2,
            (second_row.start + second_row.end) / 2,
            "centred"
        );
        assert_eq!(five.tiles[4].loc.x - five.tiles[3].loc.x, TILE + GAP);
        assert!(five.tiles[3].loc.y - five.tiles[0].loc.y == TILE + GAP);
        // The grid is centred with its lines under it, inside the output.
        for geometry in [&six, &five] {
            let top = geometry.tiles[0].loc.y;
            assert!(top > 0 && geometry.hint.loc.y + geometry.hint.size.h < 720 - top / 2);
        }
    }

    #[test]
    fn tiles_work_by_what_logind_says() {
        let all = caps(Can::Yes);
        assert_eq!(access(PowerChoice::Sleep, Some(&all)), Access::Yes);
        let mixed = PowerCaps {
            suspend: Can::Challenge,
            hibernate: Can::Na,
            reboot: Can::No,
            power_off: Can::Yes,
        };
        assert_eq!(access(PowerChoice::Sleep, Some(&mixed)), Access::NeedsAuth);
        assert_eq!(access(PowerChoice::Hibernate, Some(&mixed)), Access::No);
        assert_eq!(access(PowerChoice::Reboot, Some(&mixed)), Access::No);
        assert_eq!(access(PowerChoice::PowerOff, Some(&mixed)), Access::Yes);
        // Locking and logging out are Skarn's own; the rest wait for logind's answer.
        assert_eq!(access(PowerChoice::Lock, None), Access::Yes);
        assert_eq!(access(PowerChoice::LogOut, Some(&mixed)), Access::Yes);
        assert_eq!(access(PowerChoice::Reboot, None), Access::No);

        // A tile that does not work does nothing when pressed.
        let mut popup = PowerGridPopup::new(Some(mixed));
        assert!(popup.press(PowerChoice::Sleep, T0).is_empty());
        assert!(popup.press(PowerChoice::Reboot, T0).is_empty());
        assert_eq!(popup.armed_at(T0), None);
    }

    #[test]
    fn power_grid_arm_expires_after_3s() {
        let mut popup = PowerGridPopup::new(Some(caps(Can::Yes)));
        // The first press arms; nothing else happens.
        assert!(popup.press(PowerChoice::Reboot, T0).is_empty());
        assert_eq!(popup.armed_at(T0), Some(PowerChoice::Reboot));
        assert_eq!(
            popup.armed_at(T0 + Duration::from_millis(2999)),
            Some(PowerChoice::Reboot)
        );
        assert_eq!(popup.armed_at(T0 + ARMED_FOR), None, "lapsed at three seconds");
        assert_eq!(popup.next_change(T0), Some(T0 + ARMED_FOR));
        assert_eq!(popup.next_change(T0 + ARMED_FOR), None);

        // A second press after it lapsed arms again instead of acting.
        assert!(popup.press(PowerChoice::Reboot, T0 + ARMED_FOR).is_empty());
        assert_eq!(popup.armed_at(T0 + ARMED_FOR), Some(PowerChoice::Reboot));

        // A second press in time acts, once, and the tile is disarmed.
        let acted = popup.press(PowerChoice::Reboot, T0 + ARMED_FOR + Duration::from_secs(2));
        assert_eq!(
            acted,
            [
                Intent::ClosePopup,
                Intent::Helper {
                    body: Req::Power {
                        action: PowerAction::Reboot
                    },
                    target: ReplyTarget::None
                }
            ]
        );
        assert_eq!(popup.armed_at(T0 + ARMED_FOR + Duration::from_secs(2)), None);

        // Pressing another tile that needs arming arms that one, and the first is no longer armed.
        assert!(popup.press(PowerChoice::PowerOff, T0).is_empty());
        assert!(popup.press(PowerChoice::LogOut, T0 + Duration::from_secs(1)).is_empty());
        assert_eq!(popup.armed_at(T0 + Duration::from_secs(1)), Some(PowerChoice::LogOut));
        assert!(popup
            .press(PowerChoice::PowerOff, T0 + Duration::from_secs(2))
            .is_empty());
    }

    #[test]
    fn the_tiles_act_as_the_design_says() {
        let mut popup = PowerGridPopup::new(Some(caps(Can::Yes)));
        // Lock, Sleep and Hibernate act at once; Sleep and Hibernate lock first.
        assert_eq!(
            popup.press(PowerChoice::Lock, T0),
            [Intent::ClosePopup, Intent::Lock { then: None }]
        );
        assert_eq!(
            popup.press(PowerChoice::Sleep, T0),
            [
                Intent::ClosePopup,
                Intent::Lock {
                    then: Some(PowerAction::Suspend)
                }
            ]
        );
        assert_eq!(
            popup.press(PowerChoice::Hibernate, T0),
            [
                Intent::ClosePopup,
                Intent::Lock {
                    then: Some(PowerAction::Hibernate)
                }
            ]
        );
        // Log out and Shut down need the second press.
        assert!(popup.press(PowerChoice::LogOut, T0).is_empty());
        assert_eq!(
            popup.press(PowerChoice::LogOut, T0),
            [Intent::ClosePopup, Intent::Action(skarn_ipc::Action::EXIT)]
        );
        assert!(popup.press(PowerChoice::PowerOff, T0).is_empty());
        assert_eq!(
            popup.press(PowerChoice::PowerOff, T0),
            [
                Intent::ClosePopup,
                Intent::Helper {
                    body: Req::Power {
                        action: PowerAction::PowerOff
                    },
                    target: ReplyTarget::None
                }
            ]
        );
    }
}
