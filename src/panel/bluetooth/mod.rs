//! The Bluetooth button and its popup (05 §2.8): paired and nearby devices, drawn from the
//! helper's `Bluetooth` domain, between the Network button and the volume button.
//!
//! * the button ([`Bluetooth`], a [`Component`] on [`Slot::Bluetooth`]): a themed Nerd Font glyph
//!   for the adapter's state ([`Face`]), the tooltip (the connected devices with their batteries),
//!   the anchor `bluetooth`, a left click that toggles the popup and a middle click that powers the
//!   adapters ([`Req::BtSetPowered`]); hidden by `[panel.bluetooth] enable = false` and
//!   `show_in_bar = "never"` (the popup still opens by `panel-toggle bluetooth`), and, with
//!   `"auto"`, until the helper has published a status that says there is Bluetooth hardware or an
//!   rfkill switch (05 §2.8.1);
//! * the popup ([`BluetoothPopup`], [`PopupId::Bluetooth`]): a 400 px card with the switch and the
//!   header's buttons, the lists ([`list`], [`sort`]) and, in the states 05 §2.8.3 names, a
//!   placeholder card ([`strings::unavailable`]). It asks the helper to discover devices while it
//!   is open ([`WatchSet::BLUETOOTH`]); the helper stops 1.5 s after it closes;
//! * [`model::BtView`], the owned copy of the replicated domain.
//!
//! **Rows.** A device is one focus stop: Up and Down move between rows, Enter does the default
//! action ([`list::default_action`]: Connect, Disconnect or Pair), Right and Left expand and
//! collapse the details, Delete asks to forget a paired device. A click on the row expands it, a
//! click on its button does the default action. The details hold the address, the adapter, the
//! services, the Trust switch and Forget (which asks first). Escape closes, in order, the forget
//! question, the expanded row, the popup.
//!
//! BT.3 adds `prompt.rs`: the pairing card, with typed PINs and passkeys through
//! `cx.world.secrets` (never an [`Intent`]) and the remote-initiated prompt that opens the popup
//! without taking the keyboard ([`PanelPopup::keyboard`] = `KeyboardMode::OnClick`, the NB.0
//! spike's finding).

pub mod list;
pub mod model;
pub mod notify;
pub mod prompt;
pub mod sort;
pub mod strings;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{BtDevice, BtDeviceId, BtOp, BtPrompt, BtRfkill, PromptId, Req, Service, ServiceState, WatchSet},
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};

use self::{
    list::{Action, Item},
    model::BtView,
    sort::Row,
};
use super::{
    bar::{self, BarItem, Slot, SlotPlace, BLUETOOTH_WIDTH},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    config::ShowInBar,
    core::{model::PanelModel, ReplyTarget},
    host::{AnchorSpec, AnchorState, KeyboardMode, MouseButton},
    placeholder::Placeholder,
    theme::PanelText,
};
use crate::ui::{
    kit::{
        faded,
        layout::LayoutCx,
        measure::TextMeasure,
        rect,
        shape::{Caps, Paint, Shape},
        widget_id,
        widgets::{
            row::{list_row, panel_button, ButtonContent, Label, PanelButton, RowContent, RowIcon, ROW_PADDING},
            scroll_view, switch, switch_height, switch_width,
            tabs::tab_id,
            Ctx,
        },
        Align, Frame, Rect, WidgetId,
    },
    Activation, UiKey,
};

/// The bar button's widget.
pub const BLUETOOTH: WidgetId = widget_id("bar/bluetooth");
/// The popup's card, its message and the placeholder's buttons.
const MESSAGE: WidgetId = widget_id("bluetooth/message");
const COPY: WidgetId = widget_id("bluetooth/copy");
const TURN_ON: WidgetId = widget_id("bluetooth/turn-on");
/// The popup's background.
const BACKGROUND: WidgetId = widget_id("bluetooth/background");
/// The header's widgets.
const SWITCH: WidgetId = widget_id("bluetooth/switch");
const AIRPLANE: WidgetId = widget_id("bluetooth/airplane");
const SETTINGS: WidgetId = widget_id("bluetooth/settings");
const SCAN_AGAIN: WidgetId = widget_id("bluetooth/scan-again");
const SCAN_TEXT: WidgetId = widget_id("bluetooth/scan-text");
const AGENT: WidgetId = widget_id("bluetooth/agent");
/// The scrolling body.
const BODY: WidgetId = widget_id("bluetooth/body");
const HEADING_TEXT: WidgetId = widget_id("bluetooth/heading");
const EMPTY_TEXT: WidgetId = widget_id("bluetooth/empty");
/// Per device (`part_of`): the row, its button, the Trust switch, Forget and its question.
const ROWS: WidgetId = widget_id("bluetooth/row");
const ACTIONS: WidgetId = widget_id("bluetooth/action");
const TRUSTS: WidgetId = widget_id("bluetooth/trust");
const FORGETS: WidgetId = widget_id("bluetooth/forget");
const FORGET_YES: WidgetId = widget_id("bluetooth/forget-yes");
const FORGET_NO: WidgetId = widget_id("bluetooth/forget-no");
const DETAILS: WidgetId = widget_id("bluetooth/details");
const SPINNERS: WidgetId = widget_id("bluetooth/spinner");

/// The popup's width (05 §2.8.3).
pub const POPUP_WIDTH: i32 = 400;
/// The tallest the popup gets; its body scrolls past that.
pub const POPUP_MAX_HEIGHT: i32 = 560;
/// The least height of a card with a short line: a state is not a sliver.
const POPUP_MIN_HEIGHT: i32 = 180;
/// The room around the header and the rows.
const PAD: i32 = 12;
/// The header's height, and the line under it that says who handles pairing.
const HEADER: i32 = 52;
const AGENT_LINE: i32 = 24;
/// The header's glyph buttons.
const BUTTON: i32 = 32;
/// A row's button: its height, and the room around its label.
const PILL_HEIGHT: i32 = 28;
const PILL_PAD: i32 = 12;
/// The spinner's size.
const SPINNER: i32 = 18;
/// How often a busy spinner moves, and its steps.
const SPIN_MS: u64 = 100;
const SPIN_STEPS: u64 = 12;

/// The Nerd Font's Material Design glyphs the button and the header draw.
mod glyph {
    /// `nf-md-bluetooth`, `nf-md-bluetooth_off`, `nf-md-bluetooth_connect`.
    pub const ON: &str = "\u{f00af}";
    pub const OFF: &str = "\u{f00b2}";
    pub const CONNECTED: &str = "\u{f00b1}";
    /// `nf-md-airplane`.
    pub const AIRPLANE: &str = "\u{f001d}";
    /// `nf-md-cog`.
    pub const SETTINGS: &str = "\u{f0493}";
    /// `nf-md-alert`: a row whose last attempt failed.
    pub const ALERT: &str = "\u{f0026}";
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
        // The accent dot of a waiting prompt: always drawn, transparent when off (L45).
        let waiting = !self.view.prompts.is_empty();
        let dot = rect(
            place.rect.loc.x + place.rect.size.w / 2 + 6,
            place.rect.loc.y + place.rect.size.h / 2 - 12,
            8,
            8,
        );
        paint.frame.fill(
            (BLUETOOTH, 9),
            dot,
            if waiting {
                theme.accent
            } else {
                crate::decor::Rgba::rgba(0, 0, 0, 0)
            },
            [4.0; 4],
        );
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
        let mut lines = Vec::new();
        if let Some(prompt) = self.view.prompts.first() {
            lines.push(strings::tooltip_prompt(&prompt.name));
        }
        lines.push(match face {
            Face::Unavailable => strings::TOOLTIP_UNAVAILABLE.to_owned(),
            _ => strings::TOOLTIP.to_owned(),
        });
        match face {
            Face::Unavailable => {}
            Face::Off if self.view.adapters.is_empty() => lines.push(strings::TOOLTIP_NO_ADAPTER.to_owned()),
            Face::Off => lines.push(strings::TOOLTIP_OFF.to_owned()),
            Face::On => lines.push(strings::TOOLTIP_NONE_CONNECTED.to_owned()),
            Face::Connected => {
                let connected = self.view.connected_devices();
                match connected.as_slice() {
                    // One device: "<name> connected" with its battery.
                    [one] => lines.push(match one.battery {
                        Some(percent) => format!("{} connected ({percent}%)", one.name),
                        None => format!("{} connected", one.name),
                    }),
                    many => {
                        lines.push(strings::connected(many.len()));
                        lines.extend(
                            many.iter()
                                .map(|device| strings::connected_line(&device.name, device.battery)),
                        );
                    }
                }
            }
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

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Bluetooth {
            return None;
        }
        self.open.set(true);
        Some(Box::new(BluetoothPopup::new(self.open.clone(), self.view.clone(), cx)))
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

/// The row of device `id`, for the preview scenes that click it.
pub(crate) fn row_widget(id: BtDeviceId) -> WidgetId {
    part_of(ROWS, id.0)
}

/// The Forget button of device `id`'s details.
pub(crate) fn forget_widget(id: BtDeviceId) -> WidgetId {
    part_of(FORGETS, id.0)
}

/// What a widget of the popup is, as last laid out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Switch,
    Airplane,
    Settings,
    ScanAgain,
    CopyCommand,
    TurnOn,
    PromptField,
    PromptAccept(PromptId),
    PromptTrust(PromptId),
    PromptReject(PromptId),
    Row(BtDeviceId),
    Action(BtDeviceId),
    Trust(BtDeviceId),
    Forget(BtDeviceId),
    ForgetYes(BtDeviceId),
    ForgetNo(BtDeviceId),
}

/// The widget of `base` for device `id`: ids are never reused, so a widget never changes hands.
fn part_of(base: WidgetId, id: u64) -> WidgetId {
    tab_id(base, id as usize)
}

/// What the popup shows in its body (05 §2.8.3's state table).
enum Body {
    /// No header: the service is not there, or there is no adapter to switch.
    Card(strings::Message),
    /// The header and a card under it: Bluetooth is off.
    Off(strings::Message),
    /// The pairing card: bluetoothd waits for the user.
    Prompt(BtPrompt),
    /// The header and the lists.
    Lists,
}

/// The popup (see the module documentation).
pub struct BluetoothPopup {
    open: Rc<Cell<bool>>,
    view: BtView,
    /// The device whose details show.
    expanded: Option<BtDeviceId>,
    /// The device Forget asks about.
    confirm: Option<BtDeviceId>,
    parts: RefCell<HashMap<WidgetId, Part>>,
    /// The widget with the keyboard's focus as of the last layout: Delete, Right and Left act on
    /// its row.
    focused: Cell<Option<WidgetId>>,
    /// The program of the "Bluetooth settings" button; `None`: it is not installed, no button.
    settings: Option<Vec<String>>,
    /// The pairing card's field and its idle timer (`prompt.rs`).
    card: prompt::Card,
    /// `OnClick` when a nearby device's prompt was waiting as the popup opened: no key typed
    /// elsewhere may land here (05 §2.8.3).
    keyboard: KeyboardMode,
}

impl std::fmt::Debug for BluetoothPopup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BluetoothPopup").finish_non_exhaustive()
    }
}

/// Whether `program` is on `PATH` (or is a path that exists).
fn installed(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |path: &std::path::Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(std::path::Path::new(program));
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| executable(&dir.join(program))))
}

impl BluetoothPopup {
    fn new(open: Rc<Cell<bool>>, view: BtView, cx: &Cx<'_>) -> BluetoothPopup {
        let command = &cx.config.bluetooth.settings_command;
        let argv = command.argv_or(crate::panel::config::DEFAULT_BLUETOOTH_SETTINGS_COMMAND);
        let settings = (command.is_custom() || installed(&argv[0])).then_some(argv);
        let keyboard = if view.prompts.iter().any(|prompt| !prompt.local) {
            KeyboardMode::OnClick
        } else {
            KeyboardMode::OnOpen
        };
        BluetoothPopup {
            open,
            view,
            expanded: None,
            confirm: None,
            parts: RefCell::new(HashMap::new()),
            focused: Cell::new(None),
            settings,
            card: prompt::Card::default(),
            keyboard,
        }
    }

    /// What the body shows for the state of the service and the adapters.
    fn body(&self, world: &World) -> Body {
        if let Some(message) = strings::unavailable(world.services.get(&Service::Bluetooth)) {
            return Body::Card(message);
        }
        let Some(status) = &self.view.status else {
            return Body::Card(strings::unavailable(None).expect("no status is not ready"));
        };
        if let Some(prompt) = self.prompt() {
            return Body::Prompt(prompt.clone());
        }
        if !status.hardware && self.view.adapters.is_empty() {
            return Body::Card(strings::no_adapter());
        }
        if status.rfkill == BtRfkill::HardBlocked {
            return Body::Off(strings::hardware_blocked());
        }
        if status.rfkill == BtRfkill::SoftBlocked || !self.view.powered() {
            return Body::Off(strings::off());
        }
        Body::Lists
    }

    fn usable(&self) -> bool {
        !self.view.stale
    }

    fn lists(&self, cx: &Cx<'_>) -> sort::Lists {
        sort::lists(
            &self.view.devices,
            &self.view.adapters,
            cx.config.bluetooth.hide_unnamed,
        )
    }

    fn items(&self, cx: &Cx<'_>) -> Vec<Item> {
        let scanning = self.view.status.as_ref().is_some_and(|status| status.discovering);
        list::items(&self.lists(cx), self.expanded, scanning, self.view.powered())
    }

    fn agent_line(&self) -> Option<&'static str> {
        strings::agent_line(self.view.status.as_ref()?.agent)
    }

    /// Whether the airplane button shows: rfkill is readable, and the Network service, which
    /// switches every radio at once, is there.
    fn airplane_shown(&self, world: &World) -> bool {
        self.view
            .status
            .as_ref()
            .is_some_and(|status| status.airplane.is_some())
            && matches!(world.services.get(&Service::Network), Some(ServiceState::Ready))
    }

    fn airplane_on(&self) -> bool {
        self.view
            .status
            .as_ref()
            .and_then(|status| status.airplane)
            .is_some_and(|airplane| airplane.all_soft_blocked)
    }

    fn header_height(&self) -> i32 {
        HEADER + self.agent_line().map_or(0, |_| AGENT_LINE)
    }

    fn card_height(message: &strings::Message, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) -> i32 {
        placeholder_of(message).height(cx, lcx, width)
    }

    /// Writes the `parts` entry of `id`.
    fn note(&self, id: WidgetId, part: Part) {
        self.parts.borrow_mut().insert(id, part);
    }

    fn device(&self, id: BtDeviceId) -> Option<&BtDevice> {
        self.view.devices.iter().find(|device| device.id == id)
    }

    /// The row the keyboard's focus is on, if any.
    fn focused_row(&self) -> Option<BtDeviceId> {
        let focused = self.focused.get()?;
        match self.parts.borrow().get(&focused) {
            Some(Part::Row(id)) => Some(*id),
            _ => None,
        }
    }

    /// The request for `device`'s default action.
    fn do_default(&self, device: BtDeviceId) -> Vec<Intent> {
        let Some(found) = self.device(device) else {
            return Vec::new();
        };
        let body = match list::default_action(found) {
            Action::Connect => Req::BtConnect { device },
            Action::Disconnect => Req::BtDisconnect { device },
            Action::Pair => Req::BtPair { device },
            Action::Busy => return Vec::new(),
        };
        vec![Intent::Helper {
            body,
            target: ReplyTarget::Bluetooth,
        }]
    }

    fn toggle_expanded(&mut self, device: BtDeviceId) {
        self.expanded = if self.expanded == Some(device) {
            None
        } else {
            Some(device)
        };
        self.confirm = None;
    }
}

fn placeholder_of(message: &strings::Message) -> Placeholder {
    let glyph = glyph::OFF;
    let mut placeholder = Placeholder::new(glyph, message.headline.clone(), &message.line);
    if message.copy {
        placeholder = placeholder.with_action(strings::COPY_COMMAND);
    } else if message.turn_on {
        placeholder = placeholder.with_action(strings::TURN_ON);
    }
    placeholder
}

/// The middle of the controls row that starts at `y`.
fn middle_of(y: i32) -> i32 {
    y + list::CONTROLS / 2
}

/// A pill button: the row's and the header's text buttons. A hit, never a focus stop (the row is
/// the stop; Enter does what the pill does).
#[allow(clippy::too_many_arguments)]
fn pill(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    cx: &Cx<'_>,
    id: WidgetId,
    r: Rect,
    label: &str,
    colour: Option<crate::decor::Rgba>,
    enabled: bool,
) {
    let theme = cx.theme;
    let opacity = if enabled { 1.0 } else { 0.4 };
    let radius = ctx.theme.control_radius as f32;
    frame.fill((id, 0), r, faded(theme.card_hover, opacity), [radius; 4]);
    let hovered = enabled && ctx.state.hover == Some(id);
    let pressed = hovered && ctx.state.pressed == Some(id);
    let overlay = if hovered {
        ctx.theme.hover_overlay(pressed)
    } else {
        crate::decor::Rgba::rgba(0, 0, 0, 0)
    };
    frame.fill((id, 1), r, overlay, [radius; 4]);
    let font = theme.font(PanelText::Body);
    let line = theme.line(PanelText::Body);
    frame.text(
        (id, 2),
        rect(r.loc.x, r.loc.y + (r.size.h - line) / 2, r.size.w, line),
        label,
        font,
        faded(colour.unwrap_or(theme.text), opacity),
        Align::Centre,
    );
    if enabled {
        frame.hit(id, r, CursorIcon::Pointer);
    }
}

/// The width of a pill labelled `label`.
fn pill_width(cx: &Cx<'_>, measure: &mut TextMeasure<'_>, label: &str) -> i32 {
    measure.width(label, cx.theme.font(PanelText::Body)) + 2 * PILL_PAD
}

impl PanelPopup for BluetoothPopup {
    fn id(&self) -> PopupId {
        PopupId::Bluetooth
    }

    fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        let height = match self.body(cx.world) {
            Body::Card(message) => Self::card_height(&message, cx, lcx, POPUP_WIDTH).max(POPUP_MIN_HEIGHT),
            Body::Off(message) => {
                (self.header_height() + Self::card_height(&message, cx, lcx, POPUP_WIDTH)).max(POPUP_MIN_HEIGHT)
            }
            Body::Prompt(prompt) => self.prompt_height(&prompt, cx, lcx, POPUP_WIDTH).max(POPUP_MIN_HEIGHT),
            Body::Lists => {
                let content = list::content_height(&self.items(cx));
                (self.header_height() + content + PAD).clamp(POPUP_MIN_HEIGHT, POPUP_MAX_HEIGHT)
            }
        };
        (POPUP_WIDTH, height).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = cx.theme;
        let mut frame = Frame::new(size);
        frame.fill((BACKGROUND, 0), frame.bounds(), theme.popup, [8.0; 4]);
        self.parts.borrow_mut().clear();
        self.focused.set(lcx.state.focused);
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        match self.body(cx.world) {
            Body::Card(message) => {
                let placeholder = placeholder_of(&message);
                let content = placeholder.height(cx, lcx, size.w);
                let area = rect(0, ((size.h - content) / 2).max(0), size.w, content.min(size.h));
                placeholder.draw(&mut frame, cx, lcx, area, MESSAGE, COPY);
                if message.copy {
                    self.note(COPY, Part::CopyCommand);
                }
            }
            Body::Off(message) => {
                self.header(&mut frame, &ctx, cx, lcx, size.w);
                let placeholder = placeholder_of(&message);
                let top = self.header_height();
                let content = placeholder.height(cx, lcx, size.w);
                let area = rect(
                    0,
                    top + ((size.h - top - content) / 2).max(0),
                    size.w,
                    content.min(size.h - top),
                );
                placeholder.draw(&mut frame, cx, lcx, area, MESSAGE, TURN_ON);
                if message.turn_on {
                    self.note(TURN_ON, Part::TurnOn);
                }
            }
            Body::Prompt(prompt) => self.draw_prompt(&mut frame, &ctx, cx, lcx, &prompt, size.w),
            Body::Lists => {
                self.header(&mut frame, &ctx, cx, lcx, size.w);
                let items = self.items(cx);
                let top = self.header_height();
                let viewport = rect(0, top, size.w, (size.h - top - PAD / 2).max(0));
                let content = list::content_height(&items);
                scroll_view(&mut frame, &ctx, BODY, viewport, content, |frame, first| {
                    self.draw_items(frame, &ctx, cx, lcx, &items, first, viewport);
                });
            }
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
        let by_key = matches!(how, PanelActivation::Key(_));
        if !pressed {
            return Vec::new();
        }
        if matches!(
            part,
            Part::PromptAccept(_) | Part::PromptTrust(_) | Part::PromptReject(_) | Part::PromptField
        ) {
            return self.prompt_activate(cx, part, pressed, by_key);
        }
        let helper = |body: Req| Intent::Helper {
            body,
            target: ReplyTarget::Bluetooth,
        };
        // A popup whose helper is away does nothing but show what it had.
        if self.view.stale {
            return Vec::new();
        }
        let hard = self
            .view
            .status
            .as_ref()
            .is_some_and(|status| status.rfkill == BtRfkill::HardBlocked);
        match part {
            Part::Switch | Part::TurnOn if hard => Vec::new(),
            Part::Switch | Part::TurnOn => {
                let on = !self.view.powered()
                    || self
                        .view
                        .status
                        .as_ref()
                        .is_some_and(|s| s.rfkill != BtRfkill::Unblocked);
                vec![helper(Req::BtSetPowered { on })]
            }
            Part::Airplane => vec![helper(Req::NetSetAirplane {
                on: !self.airplane_on(),
            })],
            Part::Settings => self
                .settings
                .clone()
                .map(|argv| Intent::Action(skarn_ipc::Action::spawn(skarn_ipc::action::Command::Argv(argv))))
                .into_iter()
                .collect(),
            Part::ScanAgain => vec![helper(Req::BtScan { on: true })],
            Part::CopyCommand => vec![Intent::CopyText(strings::ENABLE_COMMAND.to_owned())],
            // Enter does the default action; a click on the row opens or closes its details.
            Part::Row(device) if by_key => self.do_default(device),
            Part::Row(device) => {
                self.toggle_expanded(device);
                Vec::new()
            }
            Part::Action(device) => self.do_default(device),
            Part::Trust(device) => self
                .device(device)
                .map(|found| {
                    helper(Req::BtSetTrusted {
                        device,
                        trusted: !found.trusted,
                    })
                })
                .into_iter()
                .collect(),
            Part::Forget(device) => {
                self.confirm = Some(device);
                Vec::new()
            }
            Part::ForgetNo(_) => {
                self.confirm = None;
                Vec::new()
            }
            Part::PromptField | Part::PromptAccept(_) | Part::PromptTrust(_) | Part::PromptReject(_) => Vec::new(),
            Part::ForgetYes(device) => {
                self.confirm = None;
                self.expanded = None;
                let _ = cx;
                vec![helper(Req::BtForget { device })]
            }
        }
    }

    fn key(&mut self, cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        if let Some(intents) = self.prompt_key(cx, key) {
            return (true, intents);
        }
        match key.modified {
            // Escape closes what is open inside the popup first, then the popup.
            Keysym::Escape if self.confirm.is_some() => {
                self.confirm = None;
                (true, Vec::new())
            }
            Keysym::Escape if self.expanded.is_some() => {
                self.expanded = None;
                (true, Vec::new())
            }
            Keysym::Right | Keysym::KP_Right => match self.focused_row() {
                Some(device) if self.expanded != Some(device) => {
                    self.toggle_expanded(device);
                    (true, Vec::new())
                }
                _ => (false, Vec::new()),
            },
            Keysym::Left | Keysym::KP_Left => match self.focused_row() {
                Some(device) if self.expanded == Some(device) => {
                    self.toggle_expanded(device);
                    (true, Vec::new())
                }
                _ => (false, Vec::new()),
            },
            Keysym::Delete | Keysym::KP_Delete => match self.focused_row().and_then(|id| self.device(id)) {
                Some(device) if device.paired => {
                    let id = device.id;
                    self.expanded = Some(id);
                    self.confirm = Some(id);
                    (true, Vec::new())
                }
                _ => (false, Vec::new()),
            },
            _ => (false, Vec::new()),
        }
    }

    fn paste(&mut self, cx: &Cx<'_>, text: String) -> bool {
        self.prompt_paste(cx, &text)
    }

    fn keyboard(&self) -> KeyboardMode {
        self.keyboard
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !world.changed.contains(DomainSet::BLUETOOTH) {
            return false;
        }
        let view = BtView::of(model);
        if self.view == view {
            return false;
        }
        self.view = view;
        // A device that is gone has nothing to expand or forget.
        if self.expanded.is_some_and(|id| self.device(id).is_none()) {
            self.expanded = None;
        }
        if self
            .confirm
            .is_some_and(|id| !self.device(id).is_some_and(|device| device.paired))
        {
            self.confirm = None;
        }
        true
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("bluetooth:popup")];
        let stale = self.view.stale;
        match self.body(cx.world) {
            Body::Card(message) => {
                anchors.push(AnchorSpec::widget("bluetooth:message", MESSAGE).label(message.headline));
                if message.copy {
                    anchors.push(AnchorSpec::widget("bluetooth:copy", COPY).label(strings::COPY_COMMAND));
                }
                return anchors;
            }
            Body::Off(message) => {
                anchors.extend(self.header_anchors(cx));
                anchors.push(AnchorSpec::widget("bluetooth:message", MESSAGE).label(message.headline));
                if message.turn_on {
                    anchors.push(
                        AnchorSpec::widget("bluetooth:turn-on", TURN_ON)
                            .label(strings::TURN_ON)
                            .state(AnchorState {
                                stale,
                                ..AnchorState::default()
                            }),
                    );
                }
                return anchors;
            }
            Body::Prompt(prompt) => {
                anchors.extend(self.prompt_anchors(cx, &prompt));
                return anchors;
            }
            Body::Lists => anchors.extend(self.header_anchors(cx)),
        }
        for item in self.items(cx) {
            let Item::Row(row) = item else { continue };
            let device = &row.device;
            let key = format!("bluetooth:row:{}", device.id.0);
            let label = list::subtitle(device, !device.paired && !device.connected);
            anchors.push(
                AnchorSpec::widget(key.clone(), part_of(ROWS, device.id.0))
                    .label(format!("{} \u{b7} {label}", row.title))
                    .state(AnchorState {
                        selected: self.expanded == Some(device.id),
                        open: device.connected,
                        stale,
                        ..AnchorState::default()
                    }),
            );
            if let Some(action) = list::default_action(device).label() {
                anchors.push(
                    AnchorSpec::widget(format!("{key}:action"), part_of(ACTIONS, device.id.0))
                        .label(action)
                        .state(AnchorState {
                            stale,
                            ..AnchorState::default()
                        }),
                );
            }
            if self.expanded == Some(device.id) && device.paired {
                anchors.push(
                    AnchorSpec::widget(format!("{key}:trust"), part_of(TRUSTS, device.id.0))
                        .label(strings::TRUST)
                        .state(AnchorState {
                            selected: device.trusted,
                            stale,
                            ..AnchorState::default()
                        }),
                );
                if self.confirm == Some(device.id) {
                    anchors.push(
                        AnchorSpec::widget(format!("{key}:forget:yes"), part_of(FORGET_YES, device.id.0))
                            .label(strings::FORGET),
                    );
                    anchors.push(
                        AnchorSpec::widget(format!("{key}:forget:no"), part_of(FORGET_NO, device.id.0))
                            .label(strings::KEEP),
                    );
                } else {
                    anchors.push(
                        AnchorSpec::widget(format!("{key}:forget"), part_of(FORGETS, device.id.0))
                            .label(strings::FORGET),
                    );
                }
            }
        }
        anchors
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        // Only a busy device's spinner moves (and a typed PIN's idle clear is due at its time):
        // nothing animates while nothing is busy.
        let spinner = self.view.devices.iter().any(|device| device.op != BtOp::Idle).then(|| {
            let step = Duration::from_millis(SPIN_MS);
            Duration::from_nanos(((now.as_nanos() / step.as_nanos() + 1) * step.as_nanos()) as u64)
        });
        match (self.card.next_change(), spinner) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.open.set(false);
        Vec::new()
    }
}

impl BluetoothPopup {
    fn header_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let stale = self.view.stale;
        let status = self.view.status.as_ref();
        let mut anchors = vec![AnchorSpec::widget("bluetooth:switch", SWITCH)
            .label(strings::SWITCH)
            .state(AnchorState {
                selected: self.view.powered() && status.is_some_and(|status| status.rfkill == BtRfkill::Unblocked),
                disabled: status.is_some_and(|status| status.rfkill == BtRfkill::HardBlocked),
                stale,
                ..AnchorState::default()
            })];
        if let Some(status) = status {
            if status.scan_capped {
                anchors.push(AnchorSpec::widget("bluetooth:scan", SCAN_AGAIN).label(strings::SCAN_AGAIN));
            } else if status.discovering {
                anchors.push(AnchorSpec::widget("bluetooth:scan", SCAN_TEXT).label(strings::SEARCHING));
            }
        }
        if self.airplane_shown(cx.world) {
            anchors.push(
                AnchorSpec::widget("bluetooth:airplane", AIRPLANE)
                    .label(strings::AIRPLANE)
                    .state(AnchorState {
                        selected: self.airplane_on(),
                        stale,
                        ..AnchorState::default()
                    }),
            );
        }
        if self.settings.is_some() {
            anchors.push(AnchorSpec::widget("bluetooth:settings", SETTINGS).label(strings::SETTINGS));
        }
        if let Some(line) = self.agent_line() {
            anchors.push(AnchorSpec::widget("bluetooth:agent", AGENT).label(line));
        }
        anchors
    }

    /// The header: the switch with the adapter under it, the scan state and the glyph buttons at
    /// the right, and the line that says who handles pairing.
    fn header(&self, frame: &mut Frame, ctx: &Ctx<'_>, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>, width: i32) {
        let theme = cx.theme;
        let usable = self.usable();
        let status = self.view.status.as_ref();
        let on = self.view.powered() && status.is_some_and(|status| status.rfkill == BtRfkill::Unblocked);

        // The glyph buttons, from the right.
        let mut right = width - PAD;
        let top = (HEADER - BUTTON) / 2;
        let glyph_font = theme.font(PanelText::Glyph);
        if self.settings.is_some() {
            right -= BUTTON;
            let r = rect(right, top, BUTTON, BUTTON);
            let button = PanelButton {
                enabled: usable,
                ..PanelButton::default()
            };
            panel_button(
                frame,
                ctx,
                SETTINGS,
                r,
                &ButtonContent::Glyph(Label::new(glyph::SETTINGS, glyph_font)),
                &button,
            );
            frame.stop(SETTINGS, r);
            self.note(SETTINGS, Part::Settings);
            right -= 4;
        }
        if self.airplane_shown(cx.world) {
            right -= BUTTON;
            let r = rect(right, top, BUTTON, BUTTON);
            let button = PanelButton {
                open: self.airplane_on(),
                enabled: usable,
                ..PanelButton::default()
            };
            panel_button(
                frame,
                ctx,
                AIRPLANE,
                r,
                &ButtonContent::Glyph(Label::new(glyph::AIRPLANE, glyph_font)),
                &button,
            );
            frame.stop(AIRPLANE, r);
            self.note(AIRPLANE, Part::Airplane);
            right -= 4;
        }

        // The scan state, against the buttons.
        let caption = theme.font(PanelText::Caption);
        let caption_line = theme.line(PanelText::Caption);
        if let Some(status) = status.filter(|_| on) {
            if status.scan_capped {
                let w = pill_width(cx, lcx.measure, strings::SCAN_AGAIN);
                right -= w;
                let r = rect(right, (HEADER - PILL_HEIGHT) / 2, w, PILL_HEIGHT);
                pill(frame, ctx, cx, SCAN_AGAIN, r, strings::SCAN_AGAIN, None, usable);
                frame.stop(SCAN_AGAIN, r);
                self.note(SCAN_AGAIN, Part::ScanAgain);
                right -= 8;
            } else if status.discovering {
                let w = lcx.measure.width(strings::SEARCHING, caption);
                right -= w;
                frame.text(
                    (SCAN_TEXT, 0),
                    rect(right, (HEADER - caption_line) / 2, w, caption_line),
                    strings::SEARCHING,
                    caption,
                    theme.subtext,
                    Align::End,
                );
            }
        }

        // The switch, with the adapter under it.
        let adapter = self
            .view
            .adapters
            .first()
            .map(|adapter| format!("{} \u{b7} {}", adapter.name, adapter.hci))
            .unwrap_or_default();
        let caption_text = (!adapter.is_empty()).then_some(adapter.as_str());
        let body_font = theme.font(PanelText::Body);
        let title_w = lcx.measure.width(strings::SWITCH, body_font);
        let sub_w = caption_text.map_or(0, |text| lcx.measure.width(text, caption));
        let label_w = (title_w.max(sub_w) + 6).min((right - PAD - 46 - 8).max(title_w));
        let h = switch_height(ctx.theme, caption_text.is_some());
        let r = rect(PAD, (HEADER - h) / 2, switch_width(label_w), h);
        // Drawn always; a hard block or a stale helper makes it do nothing (`activate`).
        switch(frame, ctx, SWITCH, r, strings::SWITCH, caption_text, on);
        self.note(SWITCH, Part::Switch);

        if let Some(line) = self.agent_line() {
            let line_h = theme.line(PanelText::Caption);
            frame.text(
                (AGENT, 0),
                rect(PAD, HEADER + (AGENT_LINE - line_h) / 2 - 4, width - 2 * PAD, line_h),
                line,
                caption,
                theme.neutral,
                Align::Start,
            );
        }
    }

    /// The body's items from `first` (the viewport's top minus the scroll offset); only those that
    /// reach the viewport are drawn.
    #[allow(clippy::too_many_arguments)]
    fn draw_items(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        cx: &Cx<'_>,
        lcx: &mut LayoutCx<'_, '_>,
        items: &[Item],
        first: i32,
        viewport: Rect,
    ) {
        let theme = cx.theme;
        let width = viewport.size.w;
        let mut y = first;
        let (view_top, view_bottom) = (viewport.loc.y, viewport.loc.y + viewport.size.h);
        for (index, item) in items.iter().enumerate() {
            let height = item.height();
            if y + height > view_top && y < view_bottom {
                match item {
                    Item::Heading(text) | Item::Divider(text) => {
                        let font = theme.font(PanelText::Caption);
                        let line = theme.line(PanelText::Caption);
                        let divider = matches!(item, Item::Divider(_));
                        if divider {
                            frame.fill(
                                (HEADING_TEXT, 1),
                                rect(PAD, y + 2, width - 2 * PAD, 1),
                                theme.divider,
                                [0.0; 4],
                            );
                        }
                        frame.text(
                            (widget_id(text), 0),
                            rect(
                                PAD + ROW_PADDING,
                                y + (list::HEADING - line) / 2 + 2,
                                width - 2 * PAD,
                                line,
                            ),
                            text,
                            font,
                            theme.subtext,
                            Align::Start,
                        );
                    }
                    Item::Empty(text) => {
                        let font = theme.font(PanelText::Body);
                        let line = theme.line(PanelText::Body);
                        frame.text(
                            (EMPTY_TEXT, index as u8),
                            rect(PAD, y + (list::EMPTY - line) / 2, width - 2 * PAD, line),
                            text,
                            font,
                            theme.subtext,
                            Align::Centre,
                        );
                    }
                    Item::Row(row) => self.draw_row(frame, ctx, cx, lcx, row, y, width),
                    Item::Details(row) => self.draw_details(frame, ctx, cx, lcx, row, y, width),
                }
            }
            y += height;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_row(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        cx: &Cx<'_>,
        lcx: &mut LayoutCx<'_, '_>,
        row: &Row,
        y: i32,
        width: i32,
    ) {
        let theme = cx.theme;
        let device = &row.device;
        let usable = self.usable();
        let id = part_of(ROWS, device.id.0);
        let area = rect(PAD, y, width - 2 * PAD, list::ROW);
        let nearby = !device.paired && !device.connected;
        let subtitle = list::subtitle(device, nearby);
        let action = list::default_action(device);
        let button_w = match action.label() {
            Some(label) => pill_width(cx, lcx.measure, label),
            None => SPINNER,
        };
        let failed = device.failure.is_some() && device.op == BtOp::Idle;
        let reserved = button_w + ROW_PADDING + if failed { 22 } else { 0 };
        let glyph_font = theme.font(PanelText::Glyph);
        let icon_colour = if device.connected { theme.accent } else { theme.text };
        list_row(
            frame,
            ctx,
            id,
            area,
            &RowContent {
                icon: Some(RowIcon::Glyph(
                    Label::new(list::kind_glyph(device.kind), glyph_font).color(icon_colour),
                )),
                icon_size: 20,
                title: &row.title,
                subtitle: Some(&subtitle),
                trailing: Some(""),
                trailing_width: reserved,
                selected: self.expanded == Some(device.id),
                enabled: usable,
                focusable: true,
            },
        );
        self.note(id, Part::Row(device.id));
        let right = area.loc.x + area.size.w - ROW_PADDING;
        let middle = area.loc.y + area.size.h / 2;
        match action.label() {
            Some(label) => {
                let r = rect(right - button_w, middle - PILL_HEIGHT / 2, button_w, PILL_HEIGHT);
                let button = part_of(ACTIONS, device.id.0);
                pill(frame, ctx, cx, button, r, label, None, usable);
                self.note(button, Part::Action(device.id));
            }
            None => {
                let r = rect(right - SPINNER, middle - SPINNER / 2, SPINNER, SPINNER);
                let phase = (lcx.now.as_millis() as u64 / SPIN_MS) % SPIN_STEPS;
                frame.shape(
                    (part_of(SPINNERS, device.id.0), 0),
                    r,
                    Shape::Arc {
                        start: phase as f32 * 360.0 / SPIN_STEPS as f32,
                        sweep: 270.0,
                        width: 2.0,
                        caps: Caps::Round,
                        paint: Paint::Solid(theme.accent),
                    },
                );
            }
        }
        // A failed attempt: text in the subtitle and this mark, in the negative colour.
        let mark = if failed {
            theme.negative
        } else {
            crate::decor::Rgba::rgba(0, 0, 0, 0)
        };
        let small = theme.font(PanelText::GlyphSmall);
        let line = theme.line(PanelText::GlyphSmall);
        frame.text(
            (part_of(SPINNERS, device.id.0), 1),
            rect(right - button_w - 22, middle - line / 2, 18, line),
            glyph::ALERT,
            small,
            mark,
            Align::Centre,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_details(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        cx: &Cx<'_>,
        lcx: &mut LayoutCx<'_, '_>,
        row: &Row,
        y: i32,
        width: i32,
    ) {
        let theme = cx.theme;
        let device = &row.device;
        let usable = self.usable();
        let area = rect(PAD + 4, y, width - 2 * PAD - 8, row.details_height());
        let id = part_of(DETAILS, device.id.0);
        frame.fill((id, 0), area, theme.card, [ctx.theme.control_radius as f32; 4]);
        let adapter = self
            .view
            .adapters
            .iter()
            .find(|adapter| adapter.id == device.adapter)
            .map(|adapter| (adapter.name.as_str(), adapter.hci.as_str()));
        let caption = theme.font(PanelText::Caption);
        let line = theme.line(PanelText::Caption);
        let mut line_y = y + list::DETAIL_PAD;
        for (index, (name, value)) in list::detail_lines(device, adapter).into_iter().enumerate() {
            let index = index as u8;
            frame.text(
                (id, 1 + 2 * index),
                rect(area.loc.x + 10, line_y + (list::DETAIL_LINE - line) / 2, 80, line),
                name,
                caption,
                theme.subtext,
                Align::Start,
            );
            frame.text(
                (id, 2 + 2 * index),
                rect(
                    area.loc.x + 94,
                    line_y + (list::DETAIL_LINE - line) / 2,
                    area.size.w - 104,
                    line,
                ),
                &value,
                caption,
                theme.text,
                Align::Start,
            );
            line_y += list::DETAIL_LINE;
        }
        // The controls: Trust and Forget, for a paired device.
        line_y += list::DETAIL_PAD;
        if !device.paired {
            return;
        }
        let body = theme.font(PanelText::Body);
        let trust_w =
            switch_width(lcx.measure.width(strings::TRUST, body)).max(lcx.measure.width(strings::FORGET_ASK, body));
        let trust = part_of(TRUSTS, device.id.0);
        let controls = rect(area.loc.x + 10, line_y, trust_w, list::CONTROLS);
        if self.confirm == Some(device.id) {
            // The question takes the Trust switch's place.
            let line = theme.line(PanelText::Body);
            frame.text(
                (id, 20),
                rect(controls.loc.x, middle_of(line_y) - line / 2, trust_w, line),
                strings::FORGET_ASK,
                body,
                theme.text,
                Align::Start,
            );
        } else if usable {
            switch(frame, ctx, trust, controls, strings::TRUST, None, device.trusted);
            self.note(trust, Part::Trust(device.id));
        }
        let right = area.loc.x + area.size.w - 10;
        let middle = line_y + list::CONTROLS / 2;
        if self.confirm == Some(device.id) {
            let keep_w = pill_width(cx, lcx.measure, strings::KEEP);
            let forget_w = pill_width(cx, lcx.measure, strings::FORGET);
            let keep = part_of(FORGET_NO, device.id.0);
            let forget = part_of(FORGET_YES, device.id.0);
            let forget_r = rect(right - forget_w, middle - PILL_HEIGHT / 2, forget_w, PILL_HEIGHT);
            let keep_r = rect(
                forget_r.loc.x - 6 - keep_w,
                middle - PILL_HEIGHT / 2,
                keep_w,
                PILL_HEIGHT,
            );
            pill(
                frame,
                ctx,
                cx,
                forget,
                forget_r,
                strings::FORGET,
                Some(theme.negative),
                usable,
            );
            pill(frame, ctx, cx, keep, keep_r, strings::KEEP, None, usable);
            frame.stop(forget, forget_r);
            frame.stop(keep, keep_r);
            self.note(forget, Part::ForgetYes(device.id));
            self.note(keep, Part::ForgetNo(device.id));
        } else {
            let w = pill_width(cx, lcx.measure, strings::FORGET);
            let forget = part_of(FORGETS, device.id.0);
            let r = rect(right - w, middle - PILL_HEIGHT / 2, w, PILL_HEIGHT);
            pill(frame, ctx, cx, forget, r, strings::FORGET, Some(theme.negative), usable);
            frame.stop(forget, r);
            self.note(forget, Part::Forget(device.id));
        }
    }
}

impl Row {
    /// The height of this row's details block.
    fn details_height(&self) -> i32 {
        list::details_height(list::detail_count(&self.device))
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
