//! The Network button and its popup (05 §2.8): Wi-Fi and Ethernet, drawn from the helper's
//! `Network` domain, between the bell and the Bluetooth button.
//!
//! **Package NB.0 provides the frame, NET.2 and NET.3 the content.** What exists:
//!
//! * the button ([`Network`], a [`Component`] on [`Slot::Network`]): a themed Nerd Font glyph for
//!   what the helper says of the link ([`Face`]), the tooltip, the anchor `network`, a left click
//!   that toggles the popup and a middle click that switches the Wi-Fi radio
//!   ([`Req::NetSetWifi`]); hidden by `[panel.network] enable = false` and `show_in_bar = "never"`
//!   (the popup still opens by `panel-toggle network`), and, with `show_in_bar = "auto"`, until the
//!   helper has said anything of the service;
//! * the popup ([`NetworkPopup`], [`PopupId::Network`]): a 400 px card that shows the placeholder
//!   of 05 §2.8.2's state table ([`strings::unavailable`]) while the service is not ready, with the
//!   button that copies the command that enables it; it asks the helper to scan while open
//!   ([`WatchSet::NETWORK`]);
//! * [`model::NetView`], the owned copy of the replicated domain the component and the popup draw
//!   from.
//!
//! What NET.2 adds (its files: `sort.rs`, `list.rs`, `details.rs`, `saved.rs`, and the bodies of
//! this file's `Face`, `draw_bar` and [`NetworkPopup`]): the glyph per signal bucket, the
//! comparator and the sections, the rows with their details and the Saved networks page. NET.3
//! adds `prompt.rs`, `hidden.rs` and `notify.rs`: the password field (through
//! `cx.world.secrets`, never an [`Intent`]), the agent's prompts in their row, the hidden-network
//! form and the failure notification from [`PanelEvent::NetAttemptFailed`].

pub mod model;
pub mod strings;

use std::{cell::Cell, rc::Rc};

use skarn_panel_proto::{
    panel::{Airplane, PrimaryLink, Req, Service, ServiceState, WatchSet, WifiRadio},
};
use smithay::utils::{Logical, Size};

use super::config::ShowInBar;
use self::model::NetView;
use super::{
    bar::{self, BarItem, Slot, SlotPlace, NETWORK_WIDTH},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{model::PanelModel, ReplyTarget},
    host::{AnchorSpec, AnchorState, MouseButton},
    placeholder::Placeholder,
    theme::PanelText,
};
use crate::{
    ui::kit::{
        layout::LayoutCx,
        measure::TextMeasure,
        rect, widget_id,
        widgets::row::{ButtonContent, Label},
        Frame, WidgetId,
    },
};

/// The bar button's widget.
pub const NETWORK: WidgetId = widget_id("bar/network");
/// The popup's card, its message and the placeholder's button.
const MESSAGE: WidgetId = widget_id("network/message");
const COPY: WidgetId = widget_id("network/copy");

/// The popup's width (05 §2.8.2).
pub const POPUP_WIDTH: i32 = 400;
/// The least height of the card: a state with a short line is not a sliver.
const POPUP_MIN_HEIGHT: i32 = 180;

/// The Nerd Font's Material Design glyphs the button draws.
mod glyph {
    /// `nf-md-wifi`, `nf-md-wifi_off`, `nf-md-wifi_alert`.
    pub const WIFI: &str = "\u{f05a9}";
    pub const WIFI_OFF: &str = "\u{f05aa}";
    pub const WIFI_ALERT: &str = "\u{f05aa}";
    /// `nf-md-ethernet`, `nf-md-lan_disconnect`.
    pub const ETHERNET: &str = "\u{f0200}";
    pub const DISCONNECTED: &str = "\u{f0319}";
    /// `nf-md-airplane`.
    pub const AIRPLANE: &str = "\u{f001d}";
}

/// What the button shows (05 §2.8.1's table, until NET.2 refines the Wi-Fi bucket and the overlays).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// The service is not ready: no NetworkManager, no helper yet.
    Unavailable,
    Airplane,
    WifiOff,
    Wired,
    Wifi,
    /// Ready, with no link.
    Disconnected,
}

impl Face {
    /// The glyph.
    pub fn glyph(self) -> &'static str {
        match self {
            Face::Unavailable => glyph::WIFI_ALERT,
            Face::Airplane => glyph::AIRPLANE,
            Face::WifiOff => glyph::WIFI_OFF,
            Face::Wired => glyph::ETHERNET,
            Face::Wifi => glyph::WIFI,
            Face::Disconnected => glyph::DISCONNECTED,
        }
    }

    /// The name tests and the anchor's label use.
    pub fn name(self) -> &'static str {
        match self {
            Face::Unavailable => "unavailable",
            Face::Airplane => "airplane",
            Face::WifiOff => "wifi-off",
            Face::Wired => "wired",
            Face::Wifi => "wifi",
            Face::Disconnected => "disconnected",
        }
    }

    /// Whether the button is drawn in the dimmed colour.
    fn dim(self) -> bool {
        matches!(
            self,
            Face::Unavailable | Face::WifiOff | Face::Airplane | Face::Disconnected
        )
    }
}

/// The Network button and the popup it opens.
#[derive(Debug, Default)]
pub struct Network {
    view: NetView,
    /// The popup is open: the helper scans while it is ([`Component::watch`]).
    open: Rc<Cell<bool>>,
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

    fn face(&self, world: &World) -> Face {
        let Some(status) = self.view.status.as_ref().filter(|_| self.ready(world)) else {
            return Face::Unavailable;
        };
        if matches!(status.rfkill, Some(Airplane { all_soft_blocked: true })) {
            return Face::Airplane;
        }
        match (status.primary, status.wifi) {
            (PrimaryLink::Wired, _) => Face::Wired,
            (PrimaryLink::Wifi, _) => Face::Wifi,
            (PrimaryLink::Other, _) => Face::Wired,
            (PrimaryLink::None, WifiRadio::Present { enabled: false, .. }) => Face::WifiOff,
            (PrimaryLink::None, _) => Face::Disconnected,
        }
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
}

/// The card of the popup for the state of the service, and whether it offers the copy button:
/// the placeholder of 05 §2.8.2's table, or, for a service that is ready, what NET.2 replaces with
/// the connection list.
fn card(world: &World) -> (Placeholder, bool) {
    let (message, glyph) = match strings::unavailable(world.services.get(&Service::Network)) {
        Some(message) => (message, glyph::WIFI_ALERT),
        None => (strings::nothing_yet(), glyph::WIFI),
    };
    let mut placeholder = Placeholder::new(glyph, message.headline.clone(), &message.line);
    if message.copy {
        placeholder = placeholder.with_action(strings::COPY_COMMAND);
    }
    (placeholder, message.copy)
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
        let face = self.face(cx.world);
        let mut glyph = Label::new(face.glyph(), theme.font(PanelText::Glyph));
        if face.dim() || self.view.stale {
            glyph = glyph.color(theme.subtext);
        }
        bar::button(
            paint,
            NETWORK,
            place.rect,
            &ButtonContent::Glyph(glyph),
            cx.open == Some(NETWORK),
            true,
        );
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let face = self.face(cx.world);
        vec![AnchorSpec::widget("network", NETWORK)
            .label(face.name())
            .state(AnchorState {
                open: cx.open == Some(NETWORK),
                disabled: face == Face::Unavailable,
                stale: self.view.stale,
                ..AnchorState::default()
            })]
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
        let mut lines = vec![match self.face(cx.world) {
            Face::Unavailable => strings::TOOLTIP_UNAVAILABLE,
            _ => strings::TOOLTIP,
        }
        .to_owned()];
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
        self.view = view;
        // The bar item reads the status, the radio and whether the helper is away.
        changed
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Network {
            return None;
        }
        self.open.set(true);
        Some(Box::new(NetworkPopup {
            open: self.open.clone(),
        }))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Network).then_some(NETWORK)
    }

    fn watch(&self) -> WatchSet {
        if self.open.get() {
            WatchSet::NETWORK
        } else {
            WatchSet::empty()
        }
    }
}

/// The popup (see the module documentation).
#[derive(Debug)]
pub struct NetworkPopup {
    open: Rc<Cell<bool>>,
}

impl PanelPopup for NetworkPopup {
    fn id(&self) -> PopupId {
        PopupId::Network
    }

    fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        let size = card(cx.world).0.size(cx, lcx, POPUP_WIDTH);
        (size.w, size.h.max(POPUP_MIN_HEIGHT)).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        frame.fill((BACKGROUND, 0), frame.bounds(), cx.theme.popup, [8.0; 4]);
        // The card sits centred in what the popup has.
        let placeholder = card(cx.world).0;
        let content = placeholder.height(cx, lcx, size.w);
        let area = rect(0, ((size.h - content) / 2).max(0), size.w, content.min(size.h));
        placeholder.draw(&mut frame, cx, lcx, area, MESSAGE, COPY);
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } if widget == COPY && card(cx.world).1 => vec![Intent::CopyText(strings::ENABLE_COMMAND.to_owned())],
            _ => Vec::new(),
        }
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let (placeholder, copy) = card(cx.world);
        let mut anchors = vec![
            AnchorSpec::surface("network:popup"),
            AnchorSpec::widget("network:message", MESSAGE).label(placeholder.headline),
        ];
        if copy {
            anchors.push(AnchorSpec::widget("network:copy", COPY).label(strings::COPY_COMMAND));
        }
        anchors
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.open.set(false);
        Vec::new()
    }
}

/// The popup's background.
const BACKGROUND: WidgetId = widget_id("network/background");

/// A popup that goes without a word (the panel off, a reload) stops the helper's scanning too.
impl Drop for NetworkPopup {
    fn drop(&mut self) {
        self.open.set(false);
    }
}

#[cfg(test)]
mod tests;
