//! The Bluetooth button and its popup (05 §2.8): paired and nearby devices, drawn from the
//! helper's `Bluetooth` domain, between the Network button and the volume button.
//!
//! **Package NB.0 provides the frame, BT.2 and BT.3 the content**, as the Network button's module
//! documents ([`super::network`]). What exists:
//!
//! * the button ([`Bluetooth`], a [`Component`] on [`Slot::Bluetooth`]): a themed Nerd Font glyph
//!   for the adapter's state ([`Face`]), the tooltip, the anchor `bluetooth`, a left click that
//!   toggles the popup and a middle click that powers the adapters ([`Req::BtSetPowered`]); hidden
//!   by `[panel.bluetooth] enable = false` and `show_in_bar = "never"` (the popup still opens by
//!   `panel-toggle bluetooth`), and, with `"auto"`, until the helper has published a status that
//!   says there is Bluetooth hardware or an rfkill switch (05 §2.8.1);
//! * the popup ([`BluetoothPopup`], [`PopupId::Bluetooth`]): a 400 px card that shows the
//!   placeholder of 05 §2.8.3's state table ([`strings::unavailable`]) while the service is not
//!   ready; it asks the helper to discover devices while open ([`WatchSet::BLUETOOTH`]);
//! * [`model::BtView`], the owned copy of the replicated domain.
//!
//! BT.2 adds `sort.rs`, `list.rs`, `details.rs` and the popup's body; BT.3 adds `prompt.rs`: the
//! pairing card, with typed PINs and passkeys through `cx.world.secrets` (never an [`Intent`])
//! and the remote-initiated prompt that opens the popup without taking the keyboard
//! ([`PanelPopup::keyboard`] = `KeyboardMode::OnClick`, the NB.0 spike's finding).

pub mod model;
pub mod sort;
pub mod strings;

use std::{cell::Cell, rc::Rc};

use skarn_panel_proto::panel::{BtRfkill, Req, Service, ServiceState, WatchSet};
use smithay::utils::{Logical, Size};

use super::config::ShowInBar;
use self::model::BtView;
use super::{
    bar::{self, BarItem, Slot, SlotPlace, BLUETOOTH_WIDTH},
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
pub const BLUETOOTH: WidgetId = widget_id("bar/bluetooth");
/// The popup's card, its message and the placeholder's button.
const MESSAGE: WidgetId = widget_id("bluetooth/message");
const COPY: WidgetId = widget_id("bluetooth/copy");
/// The popup's background.
const BACKGROUND: WidgetId = widget_id("bluetooth/background");

/// The popup's width (05 §2.8.3).
pub const POPUP_WIDTH: i32 = 400;
/// The least height of the card: a state with a short line is not a sliver.
const POPUP_MIN_HEIGHT: i32 = 180;

/// The Nerd Font's Material Design glyphs the button draws.
mod glyph {
    /// `nf-md-bluetooth`, `nf-md-bluetooth_off`, `nf-md-bluetooth_connect`.
    pub const ON: &str = "\u{f00af}";
    pub const OFF: &str = "\u{f00b2}";
    pub const CONNECTED: &str = "\u{f00b1}";
}

/// What the button shows (05 §2.8.1's table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Face {
    /// The service is not ready: no bluetoothd, no helper yet.
    Unavailable,
    /// No adapter, rfkill-blocked, or every adapter powered off.
    Off,
    On,
    Connected,
}

impl Face {
    /// The glyph.
    pub fn glyph(self) -> &'static str {
        match self {
            Face::Unavailable | Face::Off => glyph::OFF,
            Face::On => glyph::ON,
            Face::Connected => glyph::CONNECTED,
        }
    }

    /// The name tests and the anchor's label use.
    pub fn name(self) -> &'static str {
        match self {
            Face::Unavailable => "unavailable",
            Face::Off => "off",
            Face::On => "on",
            Face::Connected => "connected",
        }
    }

    /// Whether the button is drawn in the dimmed colour.
    fn dim(self) -> bool {
        matches!(self, Face::Unavailable | Face::Off)
    }
}

/// The Bluetooth button and the popup it opens.
#[derive(Debug, Default)]
pub struct Bluetooth {
    view: BtView,
    /// The popup is open: the helper discovers devices while it is ([`Component::watch`]).
    open: Rc<Cell<bool>>,
}

impl Bluetooth {
    fn service<'a>(&self, world: &'a World) -> Option<&'a ServiceState> {
        world.services.get(&Service::Bluetooth)
    }

    /// Whether the helper says the service works.
    fn ready(&self, world: &World) -> bool {
        matches!(self.service(world), Some(ServiceState::Ready))
    }

    /// Whether the button is on the bar (05 §2.8.1): never when `enable` is off or `show_in_bar` is
    /// `"never"`, always for `"always"`, and for `"auto"` once the helper's status says an adapter
    /// exists or rfkill lists a Bluetooth switch, so a machine without Bluetooth shows no icon and
    /// one whose daemon is stopped still shows the message.
    fn visible(&self, cx: &Cx<'_>) -> bool {
        let config = &cx.config.bluetooth;
        if !config.enable {
            return false;
        }
        match config.show_in_bar {
            ShowInBar::Never => false,
            ShowInBar::Always => true,
            ShowInBar::Auto => self
                .view
                .status
                .as_ref()
                .is_some_and(|status| status.hardware || status.rfkill != BtRfkill::Unknown),
        }
    }

    fn face(&self, world: &World) -> Face {
        let Some(status) = self.view.status.as_ref().filter(|_| self.ready(world)) else {
            return Face::Unavailable;
        };
        if matches!(status.rfkill, BtRfkill::SoftBlocked | BtRfkill::HardBlocked) || !self.view.powered() {
            return Face::Off;
        }
        if self.view.connected() > 0 {
            Face::Connected
        } else {
            Face::On
        }
    }

    /// What the adapters are set to by a middle click, `None` when they cannot be (no adapter, a
    /// hardware switch, a helper that is away or stale).
    fn power_toggle(&self, world: &World) -> Option<bool> {
        let status = self.view.status.as_ref()?;
        if !self.ready(world) || self.view.stale || status.rfkill == BtRfkill::HardBlocked {
            return None;
        }
        // Powering on from a soft block is the helper's job: it clears the block first.
        (status.hardware || !self.view.adapters.is_empty()).then(|| !self.view.powered())
    }
}

/// The card of the popup for the state of the service, and whether it offers the copy button:
/// the placeholder of 05 §2.8.3's table, or, for a service that is ready, what BT.2 replaces with
/// the device lists.
fn card(world: &World) -> (Placeholder, bool) {
    let (message, glyph) = match strings::unavailable(world.services.get(&Service::Bluetooth)) {
        Some(message) => (message, glyph::OFF),
        None => (strings::nothing_yet(), glyph::ON),
    };
    let mut placeholder = Placeholder::new(glyph, message.headline.clone(), &message.line);
    if message.copy {
        placeholder = placeholder.with_action(strings::COPY_COMMAND);
    }
    (placeholder, message.copy)
}

impl Component for Bluetooth {
    fn slot(&self) -> Slot {
        Slot::Bluetooth
    }

    fn bar_item(&self, cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        self.visible(cx).then_some(BarItem::Fixed(BLUETOOTH_WIDTH))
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
            BLUETOOTH,
            place.rect,
            &ButtonContent::Glyph(glyph),
            cx.open == Some(BLUETOOTH),
            true,
        );
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let face = self.face(cx.world);
        vec![AnchorSpec::widget("bluetooth", BLUETOOTH)
            .label(face.name())
            .state(AnchorState {
                open: cx.open == Some(BLUETOOTH),
                disabled: face == Face::Unavailable,
                stale: self.view.stale,
                ..AnchorState::default()
            })]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == BLUETOOTH
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Bluetooth,
                output: cx.output.to_owned(),
            }],
            PanelActivation::Click {
                button: MouseButton::Middle,
                ..
            } => self
                .power_toggle(cx.world)
                .map(|on| Intent::Helper {
                    body: Req::BtSetPowered { on },
                    target: ReplyTarget::Bluetooth,
                })
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        let face = self.face(cx.world);
        let mut lines = vec![match face {
            Face::Unavailable => strings::TOOLTIP_UNAVAILABLE.to_owned(),
            _ => strings::TOOLTIP.to_owned(),
        }];
        match face {
            Face::Unavailable => {}
            Face::Off if self.view.adapters.is_empty() => lines.push(strings::TOOLTIP_NO_ADAPTER.to_owned()),
            Face::Off => lines.push(strings::TOOLTIP_OFF.to_owned()),
            Face::On => lines.push(strings::TOOLTIP_NONE_CONNECTED.to_owned()),
            Face::Connected => lines.push(strings::connected(self.view.connected())),
        }
        if self.power_toggle(cx.world).is_some() {
            lines.push(strings::TOOLTIP_HINT.to_owned());
        }
        Some(lines.join("\n"))
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !BtView::concerns(world.changed) {
            return false;
        }
        let view = BtView::of(model);
        let changed = self.view != view;
        self.view = view;
        changed
    }

    fn popup(&mut self, id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Bluetooth {
            return None;
        }
        self.open.set(true);
        Some(Box::new(BluetoothPopup {
            open: self.open.clone(),
        }))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Bluetooth).then_some(BLUETOOTH)
    }

    fn watch(&self) -> WatchSet {
        if self.open.get() {
            WatchSet::BLUETOOTH
        } else {
            WatchSet::empty()
        }
    }
}

/// The popup (see the module documentation).
#[derive(Debug)]
pub struct BluetoothPopup {
    open: Rc<Cell<bool>>,
}

impl PanelPopup for BluetoothPopup {
    fn id(&self) -> PopupId {
        PopupId::Bluetooth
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
            AnchorSpec::surface("bluetooth:popup"),
            AnchorSpec::widget("bluetooth:message", MESSAGE).label(placeholder.headline),
        ];
        if copy {
            anchors.push(AnchorSpec::widget("bluetooth:copy", COPY).label(strings::COPY_COMMAND));
        }
        anchors
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.open.set(false);
        Vec::new()
    }
}

/// A popup that goes without a word (the panel off, a reload) stops the helper's scanning too.
impl Drop for BluetoothPopup {
    fn drop(&mut self) {
        self.open.set(false);
    }
}

#[cfg(test)]
mod tests;
