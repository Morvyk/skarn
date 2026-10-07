//! The Network button and its popup (05 §2.8): Wi-Fi and Ethernet, drawn from the helper's
//! `Network` domain, between the bell and the Bluetooth button.
//!
//! * the button ([`Network`], a [`Component`] on [`Slot::Network`]): a themed Nerd Font glyph for
//!   what the helper says of the link ([`Face`]: Ethernet, Wi-Fi by signal level, a connection
//!   being made, Wi-Fi off, airplane, nothing), the tooltip (one line per connection), the anchor
//!   `network`, a left click that toggles the popup and a middle click that switches the Wi-Fi
//!   radio ([`Req::NetSetWifi`]); a small mark for a captive portal or limited connectivity, and a
//!   dot for a failed attempt while the popup is closed; hidden by `[panel.network] enable =
//!   false` and `show_in_bar = "never"` (the popup still opens by `panel-toggle network`), and,
//!   with `show_in_bar = "auto"`, until the helper has said anything of the service;
//! * the popup ([`popup::NetworkPopup`], [`PopupId::Network`]): the header, the Connected and
//!   Available sections of rows that expand into their details, the Saved networks page and the
//!   placeholders of the states with nothing to list; it asks the helper to scan while open
//!   ([`WatchSet::NETWORK`]);
//! * [`model::NetView`], the owned copy of the replicated domain, and [`sort`], the order and the
//!   visibility of its rows.
//!
//! NET.3 adds `prompt.rs`, `hidden.rs` and `notify.rs`: the password field (through
//! `cx.world.secrets`, never an [`Intent`]), the agent's prompts in their row, the hidden-network
//! form and the failure notification from [`PanelEvent::NetAttemptFailed`].

pub mod details;
pub mod form;
pub mod model;
pub mod notify;
pub mod popup;
pub mod sort;
pub mod strings;

use std::{cell::Cell, rc::Rc};

use skarn_panel_proto::panel::{
    Airplane, ConnState, Connectivity, PrimaryLink, Req, RowKind, Service, ServiceState, WatchSet, WifiRadio,
};

use self::model::NetView;
pub use self::popup::{NetworkPopup, POPUP_WIDTH};
use super::{
    bar::{self, BarItem, NETWORK_WIDTH, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    config::ShowInBar,
    core::{ReplyTarget, model::PanelModel},
    host::{AnchorSpec, AnchorState, MouseButton},
    theme::PanelText,
};
use crate::ui::kit::{
    Align, WidgetId,
    measure::TextMeasure,
    rect, widget_id,
    widgets::row::{ButtonContent, Label},
};

/// The bar button's widget.
pub const NETWORK: WidgetId = widget_id("bar/network");

/// The Nerd Font's Material Design glyphs the popup and the button draw (names from
/// `nf-md-*`; every code point here was looked up in the font's own tables).
pub mod glyph {
    /// `nf-md-wifi_strength_outline` (no signal), then `wifi_strength_1` to `_4`.
    pub const STRENGTH: [&str; 5] = ["\u{f092f}", "\u{f091f}", "\u{f0922}", "\u{f0925}", "\u{f0928}"];
    /// `nf-md-wifi_off`, `nf-md-wifi_alert`.
    pub const WIFI_OFF: &str = "\u{f05aa}";
    pub const WIFI_ALERT: &str = "\u{f16b5}";
    /// `nf-md-ethernet`, `nf-md-ethernet_cable_off`.
    pub const ETHERNET: &str = "\u{f0200}";
    pub const ETHERNET_OFF: &str = "\u{f0202}";
    /// `nf-md-lan_disconnect`: no device, no link.
    pub const DISCONNECTED: &str = "\u{f0319}";
    /// `nf-md-airplane`.
    pub const AIRPLANE: &str = "\u{f001d}";
    /// `nf-md-lock`.
    pub const LOCK: &str = "\u{f033e}";
    /// `nf-md-refresh`, `nf-md-cog`.
    pub const REFRESH: &str = "\u{f0450}";
    pub const SETTINGS: &str = "\u{f0493}";
}

/// What the button shows (05 §2.8.1's table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// The service is not ready: no NetworkManager, no helper yet.
    Unavailable,
    Airplane,
    WifiOff,
    Wired,
    /// Connected to Wi-Fi at this level (1 to 4).
    Wifi(u8),
    /// A Wi-Fi connection is being made; the frame (0 to 3) is the animation's, from the bar's
    /// own time (no timer of its own: it moves while the bar repaints for other reasons).
    Connecting(u8),
    /// Ready, with no link.
    Disconnected,
    /// Ready, with no network device at all.
    NoDevice,
}

/// The level (1 to 4) a signal strength shows as.
pub fn level(signal: u8) -> u8 {
    match signal {
        0..=29 => 1,
        30..=54 => 2,
        55..=79 => 3,
        _ => 4,
    }
}

impl Face {
    /// The glyph.
    pub fn glyph(self) -> &'static str {
        match self {
            Face::Unavailable => glyph::WIFI_ALERT,
            Face::Airplane => glyph::AIRPLANE,
            Face::WifiOff => glyph::WIFI_OFF,
            Face::Wired => glyph::ETHERNET,
            Face::Wifi(level) => glyph::STRENGTH[usize::from(level.clamp(1, 4))],
            Face::Connecting(frame) => glyph::STRENGTH[usize::from(frame % 4) + 1],
            Face::Disconnected => glyph::STRENGTH[0],
            Face::NoDevice => glyph::DISCONNECTED,
        }
    }

    /// The name tests and the anchor's label use.
    pub fn name(self) -> &'static str {
        match self {
            Face::Unavailable => "unavailable",
            Face::Airplane => "airplane",
            Face::WifiOff => "wifi-off",
            Face::Wired => "wired",
            Face::Wifi(_) => "wifi",
            Face::Connecting(_) => "connecting",
            Face::Disconnected => "disconnected",
            Face::NoDevice => "no-device",
        }
    }

    /// Whether the button is drawn in the dimmed colour.
    fn dim(self) -> bool {
        matches!(
            self,
            Face::Unavailable | Face::WifiOff | Face::Airplane | Face::Disconnected | Face::NoDevice
        )
    }
}

/// The Network button and the popup it opens.
#[derive(Debug, Default)]
pub struct Network {
    view: NetView,
    /// The popup is open: the helper scans while it is ([`Component::watch`]).
    open: Rc<Cell<bool>>,
    /// A prompt arrived while no popup was open: open this one, without taking the keyboard.
    open_for_prompt: Cell<bool>,
    /// The next popup is the prompt's: it takes the keyboard only when clicked (05 §2.5).
    prompted: Cell<bool>,
}

impl Network {
    fn service<'a>(&self, world: &'a World) -> Option<&'a ServiceState> {
        world.services.get(&Service::Network)
    }

    /// Whether the helper says the service works.
    fn ready(&self, world: &World) -> bool {
        matches!(self.service(world), Some(ServiceState::Ready))
    }

    /// Whether the button is on the bar of `config`'s output (05 §2.8.1): never when `enable` is
    /// off or `show_in_bar` is `"never"`, always for `"always"`, and for `"auto"` once the helper
    /// has said anything of the service but that it is off.
    fn visible(&self, cx: &Cx<'_>) -> bool {
        let config = &cx.config.network;
        if !config.enable {
            return false;
        }
        match config.show_in_bar {
            ShowInBar::Never => false,
            ShowInBar::Always => true,
            ShowInBar::Auto => {
                self.view.status.is_some() || !matches!(self.service(cx.world), None | Some(ServiceState::Disabled))
            }
        }
    }

    /// The face for the wall time `mono_ms` (the connecting animation's clock).
    fn face_at(&self, world: &World, mono_ms: u128) -> Face {
        let Some(status) = self.view.status.as_ref().filter(|_| self.ready(world)) else {
            return Face::Unavailable;
        };
        if matches!(status.rfkill, Some(Airplane { all_soft_blocked: true })) {
            return Face::Airplane;
        }
        let rows = &self.view.rows;
        let connecting = rows
            .iter()
            .any(|row| row.kind == RowKind::Wifi && row.conn == ConnState::Activating);
        match (status.primary, status.wifi) {
            (PrimaryLink::Wired, _) | (PrimaryLink::Other, _) => Face::Wired,
            (PrimaryLink::Wifi, _) => {
                let signal = rows
                    .iter()
                    .find(|row| row.kind == RowKind::Wifi && row.conn == ConnState::Activated)
                    .map_or(100, |row| row.signal);
                Face::Wifi(level(signal))
            }
            (PrimaryLink::None, _) if connecting => Face::Connecting(((mono_ms / 250) % 4) as u8),
            (PrimaryLink::None, WifiRadio::Present { enabled: false, .. }) => Face::WifiOff,
            (PrimaryLink::None, WifiRadio::Absent) if self.view.devices.is_empty() => Face::NoDevice,
            (PrimaryLink::None, _) => Face::Disconnected,
        }
    }

    fn face(&self, world: &World) -> Face {
        self.face_at(world, world.wall.mono.as_millis())
    }

    /// What the Wi-Fi radio is set to by a middle click, `None` when it cannot be (no Wi-Fi
    /// device, a hardware switch, a helper that is away or stale).
    fn wifi_toggle(&self, world: &World) -> Option<bool> {
        if !self.ready(world) || self.view.stale {
            return None;
        }
        match self.view.status.as_ref()?.wifi {
            WifiRadio::Present {
                enabled,
                hardware_enabled: true,
            } => Some(!enabled),
            _ => None,
        }
    }

    /// A failed attempt the popup has not shown (it is closed): the button's dot.
    fn failed(&self, open: bool) -> bool {
        !open
            && self
                .view
                .rows
                .iter()
                .any(|row| row.failure.is_some() && row.conn == ConnState::Idle)
    }
}

impl Component for Network {
    fn slot(&self) -> Slot {
        Slot::Network
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        self.visible(cx).then_some(BarItem::Fixed(NETWORK_WIDTH))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let theme = cx.theme;
        let face = self.face_at(cx.world, cx.world.wall.mono.as_millis());
        let mut glyph = Label::new(face.glyph(), theme.font(PanelText::Glyph));
        if face.dim() || self.view.stale {
            glyph = glyph.color(theme.subtext);
        }
        let open = cx.open == Some(NETWORK);
        bar::button(paint, NETWORK, place.rect, &ButtonContent::Glyph(glyph), open, true);
        // The marks: a "!" for a network that cannot reach the internet (or wants a login), a dot
        // for an attempt that failed while the popup was closed.
        let status = self.view.status.as_ref();
        let limited =
            status.is_some_and(|status| matches!(status.connectivity, Connectivity::Limited | Connectivity::Portal));
        if limited && face != Face::Unavailable {
            let font = theme.font(PanelText::Caption);
            paint.frame.text(
                (NETWORK, 7),
                rect(
                    place.rect.loc.x + place.rect.size.w / 2 + 2,
                    place.rect.loc.y + place.rect.size.h / 2 - 2,
                    12,
                    12,
                ),
                "!",
                font,
                theme.neutral,
                Align::Centre,
            );
        }
        if !open && !self.view.prompts.is_empty() {
            // A password is waited for: the accent dot, where a failure's would be.
            paint.frame.fill(
                (NETWORK, 9),
                rect(
                    place.rect.loc.x + place.rect.size.w / 2 + 6,
                    place.rect.loc.y + place.rect.size.h / 2 - 12,
                    8,
                    8,
                ),
                theme.accent,
                [4.0; 4],
            );
        } else if self.failed(open) {
            paint.frame.fill(
                (NETWORK, 8),
                rect(
                    place.rect.loc.x + place.rect.size.w / 2 + 6,
                    place.rect.loc.y + place.rect.size.h / 2 - 12,
                    8,
                    8,
                ),
                theme.negative,
                [4.0; 4],
            );
        }
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let face = self.face(cx.world);
        vec![
            AnchorSpec::widget("network", NETWORK)
                .label(face.name())
                .state(AnchorState {
                    open: cx.open == Some(NETWORK),
                    disabled: face == Face::Unavailable,
                    stale: self.view.stale,
                    ..AnchorState::default()
                }),
        ]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == NETWORK
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Network,
                output: cx.output.to_owned(),
            }],
            PanelActivation::Click {
                button: MouseButton::Middle,
                ..
            } => self
                .wifi_toggle(cx.world)
                .map(|on| Intent::Helper {
                    body: Req::NetSetWifi { on },
                    target: ReplyTarget::Network,
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        let face = self.face(cx.world);
        let mut lines = vec![
            match face {
                Face::Unavailable => strings::TOOLTIP_UNAVAILABLE,
                _ => strings::TOOLTIP,
            }
            .to_owned(),
        ];
        match face {
            Face::Unavailable => {}
            Face::Airplane => lines.push(strings::TOOLTIP_AIRPLANE.to_owned()),
            _ => {
                let active: Vec<String> = self
                    .view
                    .rows
                    .iter()
                    .filter(|row| row.conn != ConnState::Idle)
                    .map(|row| {
                        let device = self.view.devices.iter().find(|device| device.id == row.device);
                        strings::tooltip_line(row, device)
                    })
                    .collect();
                if active.is_empty() {
                    lines.push(
                        match face {
                            Face::WifiOff => strings::TOOLTIP_WIFI_OFF,
                            _ => strings::TOOLTIP_NO_CONNECTION,
                        }
                        .to_owned(),
                    );
                } else {
                    lines.extend(active);
                }
            }
        }
        if self.wifi_toggle(cx.world).is_some() {
            lines.push(strings::TOOLTIP_HINT.to_owned());
        }
        Some(lines.join("\n"))
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !NetView::concerns(world.changed) {
            return false;
        }
        let view = NetView::of(model);
        let changed = self.view != view;
        // A prompt that was not there before, with no popup open: it opens one.
        let new_prompt = view
            .prompts
            .iter()
            .any(|prompt| !self.view.prompts.iter().any(|known| known.id == prompt.id));
        if new_prompt && !self.open.get() {
            self.open_for_prompt.set(true);
        }
        self.view = view;
        // The bar item reads the status, the radio and whether the helper is away.
        changed
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Network {
            return None;
        }
        self.open.set(true);
        let keyboard = if self.prompted.take() {
            crate::panel::host::KeyboardMode::OnClick
        } else {
            crate::panel::host::KeyboardMode::OnOpen
        };
        Some(Box::new(NetworkPopup::new(
            self.open.clone(),
            self.view.clone(),
            keyboard,
        )))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Network).then_some(NETWORK)
    }

    fn helper_events(&mut self, _events: &[crate::panel::core::PanelEvent], _world: &World) -> Vec<Intent> {
        if self.open_for_prompt.take() && !self.open.get() {
            self.prompted.set(true);
            return vec![Intent::OpenPopup { id: PopupId::Network }];
        }
        Vec::new()
    }

    fn watch(&self) -> WatchSet {
        if self.open.get() {
            WatchSet::NETWORK
        } else {
            WatchSet::empty()
        }
    }
}

#[cfg(test)]
mod tests;
