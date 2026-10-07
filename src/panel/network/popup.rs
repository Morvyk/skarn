//! The Network popup (05 §2.8.2): the header with the Wi-Fi switch, the airplane toggle, the
//! rescan and settings buttons; the Connected and Available sections of rows that expand into
//! their details; the Saved networks page; the placeholders of the states with nothing to list.
//!
//! **State.** The popup keeps its own copy of the replicated domain ([`NetView`]) and what the user
//! did to it: the expanded row, a forget that waits for its confirmation, the page. While a row is
//! expanded the list is **frozen** (KDE's delay rule, 05 §2.6.1): the rows keep the order and the
//! data they had when it expanded, except the expanded row's own, so the list does not jump under
//! the pointer.
//!
//! **Keys.** The kit moves the focus between the stops (the header's buttons, each row's body and
//! its button, the details' controls, the footer). On a row, Enter does its default action and
//! Space expands it; Delete asks to forget a saved network; Escape closes, in order, a forget
//! confirmation, the expanded row, the Saved page and the popup.
//!
//! Every action is an [`Intent`] with a request for the helper; nothing here talks to NetworkManager.

use std::{cell::Cell, cell::RefCell, collections::BTreeMap, rc::Rc, time::Duration};

use skarn_ipc::action::{Action, Command};
use skarn_panel_proto::panel::{
    ConnState, Connectivity, HiddenSecurity, NetDevice, NetRow, NetRowId, NetStatus, PromptId, PromptRef, Req, RowKind,
    Service, WifiRadio, WifiSecurity,
};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};

use super::{
    details,
    form::{self, CardTarget, Form, FormKey, FormPart, Rule},
    glyph,
    model::NetView,
    sort::{self, Section},
    strings::{self, Message},
};
use crate::{
    decor::Rgba,
    panel::{
        component::{Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
        core::{ReplyTarget, model::PanelModel},
        host::{AnchorSpec, AnchorState, KeyboardMode, MouseButton, WallWants},
        placeholder::Placeholder,
        theme::PanelText,
    },
    ui::{
        Activation, UiKey,
        kit::{
            Align, Font, Frame, LINE_HEIGHT_SCALE, Rect, TextStyle, WidgetId, faded, grow,
            layout::LayoutCx,
            rect, widget_id,
            widgets::{
                ButtonKind, Ctx, button,
                row::{Label, ROW_GAP, ROW_PADDING, RowContent, RowIcon, list_row},
                scroll_view, switch,
                tabs::tab_id,
            },
        },
    },
};

/// The popup's width (05 §2.8.2).
pub const POPUP_WIDTH: i32 = 400;

const PAD: i32 = 8;
const HEADER_H: i32 = 44;
const FOOTER_H: i32 = 44;
const BANNER_H: i32 = 36;
const NOTE_H: i32 = 24;
const SECTION_H: i32 = 28;
const ROW_H: i32 = 52;
const ROW_ICON: i32 = 24;
const BUTTON_W: i32 = 104;
const BUTTON_H: i32 = 30;
const ICON_BUTTON: i32 = 32;
const DETAIL_LINE: i32 = 20;
const DETAIL_PAD: i32 = 6;
const DETAIL_LABEL_W: i32 = 96;
const CONTROLS_H: i32 = 40;
const TAIL_H: i32 = 104;
const POPUP_MAX_HEIGHT: i32 = 560;
const POPUP_MIN_HEIGHT: i32 = 180;
/// How long each frame of the connecting animation lasts.
const SPIN_STEP: Duration = Duration::from_millis(250);

const BACKGROUND: WidgetId = widget_id("network/background");
const MESSAGE: WidgetId = widget_id("network/message");
const STATE_ACTION: WidgetId = widget_id("network/state-action");
const WIFI_SWITCH: WidgetId = widget_id("network/switch");
const AIRPLANE: WidgetId = widget_id("network/airplane");
const RESCAN: WidgetId = widget_id("network/rescan");
const SETTINGS: WidgetId = widget_id("network/settings");
const PORTAL: WidgetId = widget_id("network/portal");
const SAVED: WidgetId = widget_id("network/saved");
const BACK: WidgetId = widget_id("network/back");
const TEXT: WidgetId = widget_id("network/text");
const LIST: WidgetId = widget_id("network/list");
const SAVED_LIST: WidgetId = widget_id("network/saved-list");
const ROW: WidgetId = widget_id("network/row");
const ACTION: WidgetId = widget_id("network/row/action");
const DETAIL: WidgetId = widget_id("network/row/detail");
const AUTO: WidgetId = widget_id("network/row/auto");
const FORGET: WidgetId = widget_id("network/row/forget");
const KEEP: WidgetId = widget_id("network/row/keep");
const ROW_SETTINGS: WidgetId = widget_id("network/row/settings");
const HIDDEN: WidgetId = widget_id("network/hidden");

fn part_of(part: WidgetId, id: u64) -> WidgetId {
    tab_id(part, id as usize)
}

/// The widget of row `id` (a click on it opens the details): for the preview's scenes.
pub fn row_widget(id: NetRowId) -> WidgetId {
    part_of(ROW, id.0)
}

/// A row's button (Connect, Disconnect, Cancel): for the preview's scenes.
pub fn action_widget(id: NetRowId) -> WidgetId {
    part_of(ACTION, id.0)
}

/// The footer's "Connect to hidden network" button: for the preview's scenes.
pub const HIDDEN_BUTTON: WidgetId = HIDDEN;

/// The footer's "Saved networks" button: for the preview's scenes.
pub const SAVED_BUTTON: WidgetId = SAVED;

/// What a widget of the popup is, as last laid out.
#[derive(Clone, Debug, PartialEq)]
enum Part {
    Wifi,
    Airplane,
    Rescan,
    Settings,
    Portal,
    SavedPage,
    Back,
    State(StateAction),
    Row(NetRowId),
    Action(NetRowId),
    Detail(String),
    Auto(NetRowId),
    Forget(NetRowId),
    Keep,
    RowSettings,
    Form(FormPart),
    HiddenPage,
}

/// What the button of a placeholder does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateAction {
    /// Copy the command that starts NetworkManager.
    Copy,
    TurnOnWifi {
        hardware_off: bool,
    },
    TurnOffAirplane,
    Rescan,
}

impl StateAction {
    fn label(self) -> &'static str {
        match self {
            StateAction::Copy => strings::COPY_COMMAND,
            StateAction::TurnOnWifi { .. } => strings::TURN_ON,
            StateAction::TurnOffAirplane => strings::TURN_OFF,
            StateAction::Rescan => strings::RESCAN,
        }
    }

    fn anchor(self) -> &'static str {
        match self {
            StateAction::Copy => "network:copy",
            _ => "network:action",
        }
    }

    fn enabled(self) -> bool {
        !matches!(self, StateAction::TurnOnWifi { hardware_off: true })
    }
}

/// The pages of the popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    List,
    Saved,
    Hidden,
}

/// What the list area holds.
enum Body {
    /// Nothing to list: one message and maybe its button (headline, line, glyph, button).
    Message(Message, &'static str, Option<StateAction>),
    List(Vec<Item>),
}

enum Item {
    Section(&'static str),
    Row(Box<NetRow>),
    /// A message under the rows (Wi-Fi is off while Ethernet is listed).
    Tail(Message, &'static str, Option<StateAction>),
}

/// What the expanded part of a row ends with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Controls {
    None,
    /// "Connect automatically" and Forget.
    Known,
    /// "Network settings" (an enterprise network that has no profile).
    Settings,
}

#[derive(Debug)]
pub struct NetworkPopup {
    open: Rc<Cell<bool>>,
    view: NetView,
    page: Page,
    expanded: Option<NetRowId>,
    /// The rows as they were when the expanded one expanded.
    frozen: Option<Vec<NetRow>>,
    /// A forget waits for its confirmation.
    confirm: Option<NetRowId>,
    parts: RefCell<BTreeMap<WidgetId, Part>>,
    /// The focused widget at the last layout.
    focus: Cell<Option<WidgetId>>,
    /// The password card and the hidden-network form.
    form: Form,
    keyboard: KeyboardMode,
    /// The scroll viewport's top and bottom at the last list layout: what is outside it is not drawn.
    view_y: Cell<(i32, i32)>,
}

/// What the password card is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Card {
    /// A first connection to the secured network of this row.
    Connect(NetRowId),
    /// NetworkManager's request (a prompt).
    Prompt(PromptId),
}

/// The height of a line of `font`.
fn line(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

/// `text` cut to what fits `width` pixels in `font` (the panel's font is monospaced, 0.6 of its
/// size per character, 02 §4.4), with an ellipsis.
fn fit(text: &str, width: i32, font: Font) -> String {
    let max = ((width.max(0) as f32) / (0.6 * font.size)).floor() as usize;
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn level(signal: u8) -> usize {
    match signal {
        0 => 0,
        1..=29 => 1,
        30..=54 => 2,
        55..=79 => 3,
        _ => 4,
    }
}

/// The glyph of a row's icon at animation frame `frame`.
fn row_glyph(row: &NetRow, device: Option<&NetDevice>, frame: usize) -> &'static str {
    match row.kind {
        RowKind::Wired => {
            if row.conn == ConnState::Idle && device.is_some_and(|device| device.carrier == Some(false)) {
                glyph::ETHERNET_OFF
            } else {
                glyph::ETHERNET
            }
        }
        RowKind::Wifi => {
            if row.conn == ConnState::Activating {
                // The strength glyphs fill up, then start over.
                return glyph::STRENGTH[frame % 4 + 1];
            }
            if !row.in_range {
                return glyph::STRENGTH[0];
            }
            glyph::STRENGTH[level(row.signal).max(1)]
        }
    }
}

impl NetworkPopup {
    pub fn new(open: Rc<Cell<bool>>, view: NetView, keyboard: KeyboardMode) -> NetworkPopup {
        let form = Form::default();
        if !view.prompts.is_empty() {
            // Opened by a prompt: the field is waiting for the password.
            form.focus_field();
        }
        NetworkPopup {
            open,
            view,
            page: Page::List,
            expanded: None,
            frozen: None,
            confirm: None,
            parts: RefCell::default(),
            focus: Cell::new(None),
            form,
            keyboard,
            view_y: Cell::new((i32::MIN, i32::MAX)),
        }
    }

    /// A prompt waiting for the user's answer, or the first connection being typed for: what the
    /// password card shows, if anything.
    fn card(&self) -> Option<(Card, CardTarget)> {
        if self.page != Page::List {
            return None;
        }
        if let Some(prompt) = self.view.prompts.first() {
            return Some((
                Card::Prompt(prompt.id),
                CardTarget {
                    name: prompt.name.clone(),
                    rule: Rule::of_kind(prompt.kind),
                    retry: prompt.retry,
                },
            ));
        }
        let id = self.form.row?;
        let row = self.row_by_id(id)?;
        Some((
            Card::Connect(id),
            CardTarget {
                name: row.name,
                rule: Rule::of_security(row.security),
                retry: false,
            },
        ))
    }

    // ---- what is listed ----------------------------------------------------------------------

    fn device(&self, row: &NetRow) -> Option<&NetDevice> {
        self.view.devices.iter().find(|device| device.id == row.device)
    }

    /// The listed rows, in order: sorted from the replica, or, while a row is expanded, as they
    /// were when it expanded with that row's own data kept current.
    fn rows(&self) -> Vec<NetRow> {
        match &self.frozen {
            None => sort::listed(&self.view.rows, &self.view.devices),
            Some(frozen) => frozen
                .iter()
                .map(|row| {
                    if Some(row.id) == self.expanded {
                        self.view
                            .rows
                            .iter()
                            .find(|live| live.id == row.id)
                            .unwrap_or(row)
                            .clone()
                    } else {
                        row.clone()
                    }
                })
                .collect(),
        }
    }

    fn status(&self) -> Option<&NetStatus> {
        self.view.status.as_ref()
    }

    fn airplane(&self) -> bool {
        self.status()
            .and_then(|status| status.rfkill)
            .is_some_and(|airplane| airplane.all_soft_blocked)
    }

    fn wifi_present(&self) -> bool {
        matches!(self.status().map(|status| status.wifi), Some(WifiRadio::Present { .. }))
    }

    fn hardware_off(&self) -> bool {
        matches!(
            self.status().map(|status| status.wifi),
            Some(WifiRadio::Present {
                hardware_enabled: false,
                ..
            })
        )
    }

    fn wifi_on(&self) -> bool {
        matches!(
            self.status().map(|status| status.wifi),
            Some(WifiRadio::Present {
                enabled: true,
                hardware_enabled: true
            })
        ) && !self.airplane()
    }

    /// Whether the service works and its objects have arrived: the header and the list show.
    fn usable(&self, world: &World) -> bool {
        strings::unavailable(world.services.get(&Service::Network)).is_none()
            && self.view.status.is_some()
            && self.view.synced
    }

    /// The message (and its button) for a radio that gives no networks, if that is the state.
    fn radio_message(&self, has_wifi_rows: bool) -> Option<(Message, &'static str, Option<StateAction>)> {
        if !self.wifi_present() {
            return None;
        }
        if self.airplane() {
            return Some((
                strings::airplane_on(),
                glyph::AIRPLANE,
                Some(StateAction::TurnOffAirplane),
            ));
        }
        if !self.wifi_on() {
            let hardware_off = self.hardware_off();
            return Some((
                strings::wifi_off(hardware_off),
                glyph::WIFI_OFF,
                (!hardware_off).then_some(StateAction::TurnOnWifi { hardware_off }).or(
                    // A hardware switch cannot be undone from here: the button is there, dimmed.
                    Some(StateAction::TurnOnWifi { hardware_off: true }),
                ),
            ));
        }
        if has_wifi_rows {
            return None;
        }
        if self.status().is_some_and(|status| status.scanning) {
            return Some((strings::scanning(), glyph::STRENGTH[1], None));
        }
        Some((strings::nothing_found(), glyph::STRENGTH[0], Some(StateAction::Rescan)))
    }

    fn body(&self, world: &World) -> Body {
        if let Some(message) = strings::unavailable(world.services.get(&Service::Network)) {
            let action = message.copy.then_some(StateAction::Copy);
            return Body::Message(message, glyph::WIFI_ALERT, action);
        }
        if self.view.status.is_none() || !self.view.synced {
            return Body::Message(strings::nothing_yet(), glyph::STRENGTH[1], None);
        }
        if matches!(self.page, Page::Saved | Page::Hidden) {
            return Body::List(Vec::new());
        }
        let rows = self.rows();
        let has_wifi_rows = rows.iter().any(|row| row.kind == RowKind::Wifi);
        let radio = self.radio_message(has_wifi_rows);
        if rows.is_empty() {
            return match radio {
                Some((message, glyph, action)) => Body::Message(message, glyph, action),
                None => Body::Message(strings::no_devices(), glyph::ETHERNET_OFF, None),
            };
        }
        let mut items = Vec::new();
        for section in [Section::Connected, Section::Available] {
            let mut any = false;
            for row in rows.iter().filter(|row| sort::section(row) == section) {
                if !any {
                    items.push(Item::Section(match section {
                        Section::Connected => strings::SECTION_CONNECTED,
                        Section::Available => strings::SECTION_AVAILABLE,
                    }));
                    any = true;
                }
                items.push(Item::Row(Box::new(row.clone())));
            }
        }
        if let Some((message, glyph, action)) = radio {
            items.push(Item::Tail(message, glyph, action));
        }
        Body::List(items)
    }

    // ---- the expanded part of a row ----------------------------------------------------------

    fn controls(&self, row: &NetRow, cx: &Cx<'_>) -> Controls {
        if row.known.is_some() {
            Controls::Known
        } else if matches!(
            row.security,
            WifiSecurity::WpaEap | WifiSecurity::Wpa2Eap | WifiSecurity::Wpa3Eap
        ) && self.editor(cx)
        {
            Controls::Settings
        } else {
            Controls::None
        }
    }

    fn editor(&self, cx: &Cx<'_>) -> bool {
        cx.config.network.settings_command.is_custom() || self.status().is_some_and(|status| status.editor_available)
    }

    fn details_height(&self, row: &NetRow, cx: &Cx<'_>) -> i32 {
        let lines = details::lines(row, self.device(row)).len() as i32;
        let controls = if self.controls(row, cx) == Controls::None {
            0
        } else {
            CONTROLS_H
        };
        2 * DETAIL_PAD + lines * DETAIL_LINE + controls
    }

    fn row_height(&self, row: &NetRow, cx: &Cx<'_>) -> i32 {
        ROW_H
            + if self.expanded == Some(row.id) {
                self.details_height(row, cx)
            } else {
                0
            }
    }

    // ---- sizes -------------------------------------------------------------------------------

    fn banner_height(&self) -> i32 {
        let Some(status) = self.status() else { return 0 };
        let portal = i32::from(status.connectivity == Connectivity::Portal && status.portal_url.is_some());
        let agent = i32::from(strings::agent_line(status.agent).is_some());
        portal * BANNER_H + agent * NOTE_H
    }

    fn content_height(&self, items: &[Item], cx: &Cx<'_>) -> i32 {
        items
            .iter()
            .map(|item| match item {
                Item::Section(_) => SECTION_H,
                Item::Row(row) => self.row_height(row, cx) + 2,
                Item::Tail(..) => TAIL_H,
            })
            .sum::<i32>()
            + PAD
    }

    fn saved_rows(&self) -> Vec<NetRow> {
        let mut rows: Vec<NetRow> = self
            .view
            .rows
            .iter()
            .filter(|row| row.kind == RowKind::Wifi && row.known.is_some())
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            let used = |row: &NetRow| row.known.as_ref().and_then(|known| known.last_used);
            used(b)
                .cmp(&used(a))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    fn total_height(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> i32 {
        let world = cx.world;
        match self.body(world) {
            Body::Message(message, glyph, action) if !self.usable(world) => {
                let placeholder = placeholder(&message, glyph, action);
                placeholder.height(cx, lcx, POPUP_WIDTH).max(POPUP_MIN_HEIGHT)
            }
            Body::Message(message, glyph, action) => {
                let placeholder = placeholder(&message, glyph, action);
                (HEADER_H + self.banner_height() + placeholder.height(cx, lcx, POPUP_WIDTH) + FOOTER_H)
                    .clamp(POPUP_MIN_HEIGHT, POPUP_MAX_HEIGHT)
            }
            Body::List(_) if self.page == Page::Hidden => HEADER_H + form::HIDDEN_HEIGHT,
            Body::List(items) => {
                let content = match self.page {
                    Page::List => self.content_height(&items, cx),
                    _ => (self.saved_rows().len().max(1) as i32) * (ROW_H + 2) + PAD,
                };
                let card = if self.card().is_some() { form::CARD_HEIGHT } else { 0 };
                (HEADER_H + self.banner_height() + content + card + FOOTER_H).clamp(POPUP_MIN_HEIGHT, POPUP_MAX_HEIGHT)
            }
        }
    }
}

fn placeholder(message: &Message, glyph: &'static str, action: Option<StateAction>) -> Placeholder {
    let mut placeholder = Placeholder::new(glyph, message.headline.clone(), &message.line);
    if let Some(action) = action {
        placeholder = placeholder.with_action(action.label());
    }
    placeholder
}

/// A glyph button in `r`: the glyph centred, the hover highlight, the focus ring; inert when not
/// `enabled`. `on` draws it as switched on.
fn glyph_button(frame: &mut Frame, ctx: &Ctx<'_>, id: WidgetId, r: Rect, glyph: Label<'_>, on: bool, enabled: bool) {
    let theme = ctx.theme;
    let off = Rgba::rgba(0, 0, 0, 0);
    let radius = theme.control_radius as f32;
    let hovered = enabled && ctx.state.hover == Some(id);
    let focused = enabled && ctx.state.focus_visible && ctx.state.focused == Some(id);
    frame.fill(
        (id, 0),
        grow(r, 2),
        if focused { theme.accent } else { off },
        [radius + 2.0; 4],
    );
    let pressed = hovered && ctx.state.pressed == Some(id);
    frame.fill((id, 1), r, if on { theme.active } else { off }, [radius; 4]);
    frame.fill(
        (id, 2),
        r,
        if hovered { theme.hover_overlay(pressed) } else { off },
        [radius; 4],
    );
    let opacity = if enabled { 1.0 } else { 0.4 };
    let height = line(glyph.font);
    frame.text(
        (id, 3),
        rect(r.loc.x, r.loc.y + (r.size.h - height) / 2, r.size.w, height),
        glyph.text,
        glyph.font,
        faded(
            glyph.color.unwrap_or(if on { theme.accent } else { theme.text }),
            opacity,
        ),
        Align::Centre,
    );
    if enabled {
        frame.hit(id, r, CursorIcon::Pointer);
        frame.stop(id, r);
    }
}

/// What a layout draws with.
struct Draw<'a, 'f> {
    frame: &'f mut Frame,
    ctx: Ctx<'a>,
    cx: &'a Cx<'a>,
    now: Duration,
    usable: bool,
}

impl NetworkPopup {
    fn note(&self, part: Part, id: WidgetId) {
        self.parts.borrow_mut().insert(id, part);
    }

    fn glyph_font(draw: &Draw<'_, '_>) -> Font {
        draw.cx.theme.font(PanelText::GlyphSmall)
    }

    // ---- the header --------------------------------------------------------------------------

    fn header(&self, draw: &mut Draw<'_, '_>, width: i32) {
        let theme = draw.cx.theme;
        let y = (HEADER_H - ICON_BUTTON) / 2;
        let mut right = width - PAD;
        let font = Self::glyph_font(draw);
        let usable = draw.usable;

        if self.editor(draw.cx) {
            right -= ICON_BUTTON;
            glyph_button(
                draw.frame,
                &draw.ctx,
                SETTINGS,
                rect(right, y, ICON_BUTTON, ICON_BUTTON),
                Label::new(glyph::SETTINGS, font),
                false,
                usable,
            );
            self.note(Part::Settings, SETTINGS);
            right -= 4;
        }
        if self.wifi_present() {
            right -= ICON_BUTTON;
            let scanning = self.status().is_some_and(|status| status.scanning);
            glyph_button(
                draw.frame,
                &draw.ctx,
                RESCAN,
                rect(right, y, ICON_BUTTON, ICON_BUTTON),
                Label::new(glyph::REFRESH, font).color(if scanning { theme.accent } else { theme.text }),
                false,
                usable && self.wifi_on(),
            );
            self.note(Part::Rescan, RESCAN);
            right -= 4;
        }
        if self.status().is_some_and(|status| status.rfkill.is_some()) {
            right -= ICON_BUTTON;
            glyph_button(
                draw.frame,
                &draw.ctx,
                AIRPLANE,
                rect(right, y, ICON_BUTTON, ICON_BUTTON),
                Label::new(glyph::AIRPLANE, font),
                self.airplane(),
                usable,
            );
            self.note(Part::Airplane, AIRPLANE);
            right -= 4;
        }
        if self.wifi_present() {
            let hardware = self.hardware_off();
            let caption = hardware.then_some(strings::WIFI_HARDWARE_OFF);
            let height = widgets_switch_height(draw, caption.is_some());
            let area = rect(PAD + 4, (HEADER_H - height) / 2, (right - PAD - 8).max(0), height);
            switch(
                draw.frame,
                &draw.ctx,
                WIFI_SWITCH,
                area,
                strings::WIFI_SWITCH,
                caption,
                self.wifi_on(),
            );
            self.note(Part::Wifi, WIFI_SWITCH);
        }
    }

    // ---- banners -----------------------------------------------------------------------------

    fn banners(&self, draw: &mut Draw<'_, '_>, mut y: i32, width: i32) -> i32 {
        let theme = draw.cx.theme;
        let Some(status) = self.status() else { return y };
        if let (Connectivity::Portal, Some(_)) = (status.connectivity, &status.portal_url) {
            let body = theme.font(PanelText::Body);
            draw.frame.fill(
                (TEXT, 1),
                rect(PAD, y, width - 2 * PAD, BANNER_H - 4),
                theme.card,
                [draw.ctx.theme.control_radius as f32; 4],
            );
            draw.frame.text(
                (TEXT, 2),
                rect(
                    PAD + 10,
                    y + (BANNER_H - 4 - line(body)) / 2,
                    width - 2 * PAD - BUTTON_W - 24,
                    line(body),
                ),
                strings::PORTAL,
                body,
                theme.text,
                Align::Start,
            );
            let r = rect(width - PAD - BUTTON_W - 4, y + 1, BUTTON_W, BUTTON_H);
            button(
                draw.frame,
                &draw.ctx,
                PORTAL,
                r,
                strings::LOG_IN,
                ButtonKind::Primary,
                draw.usable,
            );
            self.note(Part::Portal, PORTAL);
            y += BANNER_H;
        }
        if let Some(text) = strings::agent_line(status.agent) {
            let caption = theme.font(PanelText::Caption);
            draw.frame.text(
                (TEXT, 3),
                rect(
                    PAD + 4,
                    y + (NOTE_H - line(caption)) / 2,
                    width - 2 * PAD - 8,
                    line(caption),
                ),
                &fit(text, width - 2 * PAD - 8, caption),
                caption,
                theme.neutral,
                Align::Start,
            );
            y += NOTE_H;
        }
        y
    }

    // ---- rows --------------------------------------------------------------------------------

    /// What a row's button says, what it does, and whether it is a button at all.
    fn action_of(&self, row: &NetRow) -> (&'static str, bool) {
        match row.conn {
            ConnState::Activated => (strings::DISCONNECT, true),
            ConnState::Activating => (strings::CANCEL, true),
            ConnState::Deactivating => (strings::DISCONNECT, false),
            ConnState::Idle => match row.kind {
                RowKind::Wired => (strings::CONNECT, row.in_range),
                RowKind::Wifi => (strings::CONNECT, row.in_range || row.known.is_some()),
            },
        }
    }

    fn row(&self, draw: &mut Draw<'_, '_>, row: &NetRow, y: i32, width: i32, title: &str) -> i32 {
        let theme = draw.cx.theme;
        let id = part_of(ROW, row.id.0);
        let expanded = self.expanded == Some(row.id);
        let x = PAD;
        let w = width - 2 * PAD;
        let body_w = w - BUTTON_W - 8;
        let device = self.device(row);
        let now = draw.cx.now;
        let subtitle = strings::subtitle(row, device, now.unix_ms / 1000, now.utc_offset_s);
        let frame_index = (draw.now.as_millis() / SPIN_STEP.as_millis()) as usize;
        let glyph_font = theme.font(PanelText::Glyph);
        let icon = row_glyph(row, device, frame_index);
        let tint = if row.in_range || row.kind == RowKind::Wired {
            None
        } else {
            Some(theme.subtext)
        };
        let icon_label = match tint {
            Some(colour) => Label::new(icon, glyph_font).color(colour),
            None => Label::new(icon, glyph_font),
        };
        let kit = draw.ctx.theme;
        let title_font = kit.font(TextStyle::Body);
        let caption_font = kit.font(TextStyle::Caption);
        let text_x = x + ROW_PADDING + ROW_ICON + ROW_GAP;
        let text_w = body_w - (text_x - x) - ROW_PADDING;
        let shown = fit(title, text_w, title_font);
        list_row(
            draw.frame,
            &draw.ctx,
            id,
            rect(x, y, body_w, ROW_H),
            &RowContent {
                icon: Some(RowIcon::Glyph(icon_label)),
                icon_size: ROW_ICON,
                title: &shown,
                // The subtitle is drawn below, in its own colour.
                subtitle: Some(""),
                selected: expanded,
                enabled: draw.usable,
                focusable: true,
                ..RowContent::default()
            },
        );
        self.note(Part::Row(row.id), id);
        // The subtitle, in the negative colour for a failure.
        let (title_h, caption_h) = (line(title_font), line(caption_font));
        let top = y + ROW_H / 2 - (title_h + caption_h) / 2;
        let failed = row.failure.is_some() && row.conn == ConnState::Idle;
        draw.frame.text(
            (id, 40),
            rect(text_x, top + title_h, text_w.max(0), caption_h),
            &fit(&subtitle, text_w, caption_font),
            caption_font,
            if failed {
                theme.negative
            } else {
                faded(kit.text_dim, if draw.usable { 1.0 } else { 0.4 })
            },
            Align::Start,
        );
        // The lock over the icon's corner.
        if row.kind == RowKind::Wifi && strings::locked(row.security) {
            let small = theme.font(PanelText::Caption);
            draw.frame.text(
                (id, 41),
                rect(x + ROW_PADDING + ROW_ICON - 8, y + ROW_H / 2 + 2, 12, line(small)),
                glyph::LOCK,
                small,
                theme.subtext,
                Align::Centre,
            );
        }
        // The button.
        let (label, enabled) = self.action_of(row);
        let action_id = part_of(ACTION, row.id.0);
        button(
            draw.frame,
            &draw.ctx,
            action_id,
            rect(x + w - BUTTON_W, y + (ROW_H - BUTTON_H) / 2, BUTTON_W, BUTTON_H),
            label,
            ButtonKind::Secondary,
            enabled && draw.usable,
        );
        self.note(Part::Action(row.id), action_id);
        let mut used = ROW_H;
        if expanded {
            used += self.details(draw, row, y + ROW_H, width);
        }
        used
    }

    /// The expanded part of `row` at `y`; its height.
    fn details(&self, draw: &mut Draw<'_, '_>, row: &NetRow, y: i32, width: i32) -> i32 {
        let theme = draw.cx.theme;
        let lines = details::lines(row, self.device(row));
        let kit = draw.ctx.theme;
        let (label_font, value_font) = (kit.font(TextStyle::Caption), kit.font(TextStyle::Body));
        let x = PAD + ROW_PADDING;
        let value_x = x + DETAIL_LABEL_W;
        let value_w = width - PAD - ROW_PADDING - value_x;
        let mut at = y + DETAIL_PAD;
        let (view_top, view_bottom) = self.view_y.get();
        for (index, detail) in lines.iter().enumerate() {
            if at + DETAIL_LINE <= view_top || at >= view_bottom {
                at += DETAIL_LINE;
                continue;
            }
            let id = part_of(DETAIL, row.id.0 * 64 + index as u64);
            draw.frame.text(
                (id, 0),
                rect(
                    x,
                    at + (DETAIL_LINE - line(label_font)) / 2,
                    DETAIL_LABEL_W,
                    line(label_font),
                ),
                detail.label,
                label_font,
                kit.text_dim,
                Align::Start,
            );
            draw.frame.text(
                (id, 1),
                rect(
                    value_x,
                    at + (DETAIL_LINE - line(value_font)) / 2,
                    value_w.max(0),
                    line(value_font),
                ),
                &fit(&detail.value, value_w, value_font),
                value_font,
                theme.text,
                Align::Start,
            );
            draw.frame
                .hit(id, rect(value_x, at, value_w.max(0), DETAIL_LINE), CursorIcon::Text);
            self.note(Part::Detail(detail.value.clone()), id);
            at += DETAIL_LINE;
        }
        let mut height = 2 * DETAIL_PAD + lines.len() as i32 * DETAIL_LINE;
        let controls_in_view = at + 4 + BUTTON_H > view_top && at + 4 < view_bottom;
        match self.controls(row, draw.cx) {
            Controls::None => {}
            Controls::Settings if !controls_in_view => height += CONTROLS_H,
            Controls::Known if !controls_in_view => height += CONTROLS_H,
            Controls::Settings => {
                let id = part_of(ROW_SETTINGS, row.id.0);
                button(
                    draw.frame,
                    &draw.ctx,
                    id,
                    rect(x, at + 4, 160, BUTTON_H),
                    strings::SETTINGS,
                    ButtonKind::Secondary,
                    draw.usable,
                );
                self.note(Part::RowSettings, id);
                height += CONTROLS_H;
            }
            Controls::Known => {
                self.known_controls(draw, row, at + 4, width);
                height += CONTROLS_H;
            }
        }
        height
    }

    /// "Connect automatically" and Forget, or the forget's confirmation, at `y`.
    fn known_controls(&self, draw: &mut Draw<'_, '_>, row: &NetRow, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let Some(known) = &row.known else { return };
        let x = PAD + ROW_PADDING;
        let right = width - PAD - ROW_PADDING;
        if self.confirm == Some(row.id) {
            let body = theme.font(PanelText::Body);
            let question = format!("Forget {}?", row.name);
            draw.frame.text(
                (part_of(DETAIL, row.id.0 * 64 + 63), 2),
                rect(x, y + (BUTTON_H - line(body)) / 2, right - x - 2 * 76 - 8, line(body)),
                &fit(&question, right - x - 2 * 76 - 8, body),
                body,
                theme.text,
                Align::Start,
            );
            let forget = part_of(FORGET, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                forget,
                rect(right - 2 * 76 - 4, y, 76, BUTTON_H),
                strings::FORGET,
                ButtonKind::Primary,
                draw.usable,
            );
            self.note(Part::Forget(row.id), forget);
            let keep = part_of(KEEP, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                keep,
                rect(right - 76, y, 76, BUTTON_H),
                strings::KEEP,
                ButtonKind::Secondary,
                draw.usable,
            );
            self.note(Part::Keep, keep);
        } else {
            let auto = part_of(AUTO, row.id.0);
            switch(
                draw.frame,
                &draw.ctx,
                auto,
                rect(x, y, right - x - BUTTON_W - 8, BUTTON_H),
                strings::AUTOCONNECT,
                None,
                known.autoconnect,
            );
            self.note(Part::Auto(row.id), auto);
            let forget = part_of(FORGET, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                forget,
                rect(right - BUTTON_W, y, BUTTON_W, BUTTON_H),
                strings::FORGET,
                ButtonKind::Secondary,
                draw.usable,
            );
            self.note(Part::Forget(row.id), forget);
        }
    }

    // ---- the body ----------------------------------------------------------------------------

    fn tail(
        &self,
        draw: &mut Draw<'_, '_>,
        message: &Message,
        glyph_: &'static str,
        action: Option<StateAction>,
        y: i32,
        width: i32,
    ) {
        let theme = draw.cx.theme;
        let glyph_font = theme.font(PanelText::Title);
        let strong = theme.font(PanelText::Strong);
        let caption = theme.font(PanelText::Caption);
        let x = PAD + 4;
        draw.frame.text(
            (MESSAGE, 0),
            rect(x, y + 8, 28, line(glyph_font)),
            glyph_,
            glyph_font,
            theme.subtext,
            Align::Centre,
        );
        let text_x = x + 36;
        let text_w = width - PAD - text_x;
        draw.frame.text(
            (MESSAGE, 1),
            rect(text_x, y + 8, text_w, line(strong)),
            &fit(&message.headline, text_w, strong),
            strong,
            theme.text,
            Align::Start,
        );
        draw.frame.text(
            (MESSAGE, 2),
            rect(text_x, y + 8 + line(strong), text_w, line(caption)),
            &fit(&message.line, text_w, caption),
            caption,
            theme.subtext,
            Align::Start,
        );
        if let Some(action) = action {
            button(
                draw.frame,
                &draw.ctx,
                STATE_ACTION,
                rect(text_x, y + TAIL_H - BUTTON_H - 8, 140, BUTTON_H),
                action.label(),
                ButtonKind::Secondary,
                draw.usable && action.enabled(),
            );
            self.note(Part::State(action), STATE_ACTION);
        }
    }

    fn list_page(&self, draw: &mut Draw<'_, '_>, items: &[Item], viewport: Rect, width: i32) {
        let content = self.content_height(items, draw.cx);
        let ctx = draw.ctx;
        let (frame, cx, now, usable) = (&mut *draw.frame, draw.cx, draw.now, draw.usable);
        let rows: Vec<NetRow> = items
            .iter()
            .filter_map(|item| match item {
                Item::Row(row) => Some(NetRow::clone(row)),
                _ => None,
            })
            .collect();
        scroll_view(frame, &ctx, LIST, viewport, content, |frame, top| {
            let mut draw = Draw {
                frame,
                ctx,
                cx,
                now,
                usable,
            };
            let mut y = top;
            let (view_top, view_bottom) = (viewport.loc.y, viewport.loc.y + viewport.size.h);
            self.view_y.set((view_top, view_bottom));
            for item in items {
                // Only what is in view is drawn (an element per primitive, and nothing cut away).
                let height = match item {
                    Item::Section(_) => SECTION_H,
                    Item::Row(row) => self.row_height(row, cx) + 2,
                    Item::Tail(..) => TAIL_H,
                };
                if y + height <= view_top || y >= view_bottom {
                    y += height;
                    continue;
                }
                match item {
                    Item::Section(title) => {
                        let font = cx.theme.font(PanelText::Caption);
                        draw.frame.text(
                            (TEXT, 20 + u8::from(*title == strings::SECTION_AVAILABLE)),
                            rect(
                                PAD + 4,
                                y + (SECTION_H - line(font)) / 2 + 2,
                                width - 2 * PAD,
                                line(font),
                            ),
                            title,
                            font,
                            cx.theme.subtext,
                            Align::Start,
                        );
                        y += SECTION_H;
                    }
                    Item::Row(row) => {
                        let title = sort::display_name(row, &rows, &self.view.devices);
                        y += self.row(&mut draw, row, y, width, &title) + 2;
                    }
                    Item::Tail(message, glyph, action) => {
                        self.tail(&mut draw, message, glyph, *action, y, width);
                        y += TAIL_H;
                    }
                }
            }
        });
    }

    // ---- the Saved networks page -------------------------------------------------------------

    fn saved_page(&self, draw: &mut Draw<'_, '_>, viewport: Rect, width: i32) {
        let rows = self.saved_rows();
        let content = (rows.len().max(1) as i32) * (ROW_H + 2) + PAD;
        let ctx = draw.ctx;
        let (frame, cx, now, usable) = (&mut *draw.frame, draw.cx, draw.now, draw.usable);
        scroll_view(frame, &ctx, SAVED_LIST, viewport, content, |frame, top| {
            let mut draw = Draw {
                frame,
                ctx,
                cx,
                now,
                usable,
            };
            if rows.is_empty() {
                let font = cx.theme.font(PanelText::Body);
                draw.frame.text(
                    (TEXT, 30),
                    rect(PAD, top + 12, width - 2 * PAD, line(font)),
                    strings::NO_SAVED,
                    font,
                    cx.theme.subtext,
                    Align::Centre,
                );
                return;
            }
            let mut y = top;
            for row in &rows {
                self.saved_row(&mut draw, row, y, width);
                y += ROW_H + 2;
            }
        });
    }

    fn saved_row(&self, draw: &mut Draw<'_, '_>, row: &NetRow, y: i32, width: i32) {
        let theme = draw.cx.theme;
        let kit = draw.ctx.theme;
        let Some(known) = &row.known else { return };
        let id = part_of(ROW, row.id.0);
        let x = PAD;
        let w = width - 2 * PAD;
        let right = x + w;
        let confirming = self.confirm == Some(row.id);
        let (forget_w, switch_w) = (76, 46);
        let controls_w = if confirming {
            2 * forget_w + 4
        } else {
            switch_w + 8 + forget_w
        };
        let text_x = x + ROW_PADDING + ROW_ICON + ROW_GAP;
        let text_w = w - (text_x - x) - controls_w - 2 * ROW_PADDING;
        let title_font = kit.font(TextStyle::Body);
        let caption_font = kit.font(TextStyle::Caption);
        let icon = row_glyph(row, self.device(row), 0);
        let now = draw.cx.now;
        let used = match known.last_used {
            Some(then) => format!(
                "Last used {}",
                strings::last_used(now.unix_ms / 1000, then as i64, now.utc_offset_s)
            ),
            None => "Never used".to_owned(),
        };
        let (title_h, caption_h) = (line(title_font), line(caption_font));
        let top = y + ROW_H / 2 - (title_h + caption_h) / 2;
        draw.frame.text(
            (id, 50),
            rect(
                x + ROW_PADDING,
                y + (ROW_H - line(theme.font(PanelText::Glyph))) / 2,
                ROW_ICON,
                line(theme.font(PanelText::Glyph)),
            ),
            icon,
            theme.font(PanelText::Glyph),
            if row.in_range { theme.text } else { theme.subtext },
            Align::Centre,
        );
        draw.frame.text(
            (id, 51),
            rect(text_x, top, text_w.max(0), title_h),
            &fit(&row.name, text_w, title_font),
            title_font,
            theme.text,
            Align::Start,
        );
        draw.frame.text(
            (id, 52),
            rect(text_x, top + title_h, text_w.max(0), caption_h),
            &fit(&used, text_w, caption_font),
            caption_font,
            kit.text_dim,
            Align::Start,
        );
        if confirming {
            let forget = part_of(FORGET, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                forget,
                rect(right - 2 * forget_w - 4, y + (ROW_H - BUTTON_H) / 2, forget_w, BUTTON_H),
                strings::FORGET,
                ButtonKind::Primary,
                draw.usable,
            );
            self.note(Part::Forget(row.id), forget);
            let keep = part_of(KEEP, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                keep,
                rect(right - forget_w, y + (ROW_H - BUTTON_H) / 2, forget_w, BUTTON_H),
                strings::KEEP,
                ButtonKind::Secondary,
                draw.usable,
            );
            self.note(Part::Keep, keep);
        } else {
            let auto = part_of(AUTO, row.id.0);
            switch(
                draw.frame,
                &draw.ctx,
                auto,
                rect(right - forget_w - 8 - switch_w, y + (ROW_H - 24) / 2, switch_w, 24),
                "",
                None,
                known.autoconnect,
            );
            self.note(Part::Auto(row.id), auto);
            let forget = part_of(FORGET, row.id.0);
            button(
                draw.frame,
                &draw.ctx,
                forget,
                rect(right - forget_w, y + (ROW_H - BUTTON_H) / 2, forget_w, BUTTON_H),
                strings::FORGET,
                ButtonKind::Secondary,
                draw.usable,
            );
            self.note(Part::Forget(row.id), forget);
        }
    }

    // ---- the footer --------------------------------------------------------------------------

    fn footer(&self, draw: &mut Draw<'_, '_>, y: i32, width: i32) {
        let r = rect(PAD, y + (FOOTER_H - BUTTON_H) / 2, 140, BUTTON_H);
        button(
            draw.frame,
            &draw.ctx,
            SAVED,
            r,
            &format!("{}…", strings::SAVED_NETWORKS),
            ButtonKind::Secondary,
            draw.usable,
        );
        self.note(Part::SavedPage, SAVED);
        let hidden = rect(
            PAD + 140 + 8,
            y + (FOOTER_H - BUTTON_H) / 2,
            width - 2 * PAD - 140 - 8,
            BUTTON_H,
        );
        button(
            draw.frame,
            &draw.ctx,
            HIDDEN,
            hidden,
            &format!("{}…", strings::HIDDEN_BUTTON),
            ButtonKind::Secondary,
            draw.usable,
        );
        self.note(Part::HiddenPage, HIDDEN);
    }

    fn saved_header(&self, draw: &mut Draw<'_, '_>, width: i32, title: &str) {
        let theme = draw.cx.theme;
        button(
            draw.frame,
            &draw.ctx,
            BACK,
            rect(PAD, (HEADER_H - BUTTON_H) / 2, 72, BUTTON_H),
            strings::BACK,
            ButtonKind::Secondary,
            true,
        );
        self.note(Part::Back, BACK);
        let strong = theme.font(PanelText::Strong);
        draw.frame.text(
            (TEXT, 40),
            rect(
                PAD + 72 + 12,
                (HEADER_H - line(strong)) / 2,
                width - 2 * PAD - 84,
                line(strong),
            ),
            title,
            strong,
            theme.text,
            Align::Start,
        );
    }
}

fn widgets_switch_height(draw: &Draw<'_, '_>, caption: bool) -> i32 {
    crate::ui::kit::widgets::switch_height(draw.ctx.theme, caption)
}

// ---- activations -------------------------------------------------------------------------------

impl NetworkPopup {
    fn helper(body: Req) -> Intent {
        Intent::Helper {
            body,
            target: ReplyTarget::Network,
        }
    }

    fn row_by_id(&self, id: NetRowId) -> Option<NetRow> {
        self.view.rows.iter().find(|row| row.id == id).cloned()
    }

    fn expand(&mut self, id: NetRowId) {
        if self.expanded == Some(id) {
            self.collapse();
        } else {
            self.confirm = None;
            self.form.close();
            self.frozen = Some(sort::listed(&self.view.rows, &self.view.devices));
            self.expanded = Some(id);
        }
    }

    fn collapse(&mut self) {
        self.form.row = None;
        self.form.clear();
        self.expanded = None;
        self.frozen = None;
        self.confirm = None;
    }

    /// The default action of a row: connect, disconnect or cancel.
    fn default_action(&mut self, id: NetRowId) -> Vec<Intent> {
        let Some(row) = self.row_by_id(id) else {
            return Vec::new();
        };
        match row.conn {
            ConnState::Activated | ConnState::Activating => vec![Self::helper(Req::NetDisconnect { row: id })],
            ConnState::Deactivating => Vec::new(),
            ConnState::Idle => {
                let known_or_open = row.known.is_some()
                    || row.kind == RowKind::Wired
                    || matches!(row.security, WifiSecurity::None | WifiSecurity::Owe);
                if known_or_open {
                    vec![Self::helper(Req::NetActivate { row: id })]
                } else {
                    // A secured network with no profile needs its password first: the row opens
                    // and the password card asks for it.
                    if self.expanded != Some(id) {
                        self.expand(id);
                    }
                    self.form.open_connect(id);
                    Vec::new()
                }
            }
        }
    }

    /// Enter or Connect on the password card: the password goes to the helper through the outbox.
    fn submit_card(&mut self, cx: &Cx<'_>) -> Vec<Intent> {
        let Some((card, target)) = self.card() else {
            return Vec::new();
        };
        if !target.rule.accepts(self.form.chars()) {
            return Vec::new();
        }
        let Some(secret) = self.form.take_secret() else {
            return Vec::new();
        };
        match card {
            Card::Connect(row) => {
                cx.world.secrets.net_connect(row, secret);
                self.form.close();
            }
            Card::Prompt(id) => cx.world.secrets.answer(PromptRef::Net(id), secret),
        }
        Vec::new()
    }

    /// Cancel on the password card: a prompt is declined, a first connection is dropped.
    fn cancel_card(&mut self) -> Vec<Intent> {
        match self.card() {
            Some((Card::Prompt(id), _)) => {
                self.form.clear();
                vec![Self::helper(Req::PromptDecision {
                    prompt: PromptRef::Net(id),
                    accept: false,
                    trust: false,
                })]
            }
            Some((Card::Connect(_), _)) => {
                self.form.close();
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// Connect on the hidden-network form.
    fn submit_hidden(&mut self, cx: &Cx<'_>) -> Vec<Intent> {
        if !self.form.hidden_ready() {
            return Vec::new();
        }
        let security = self.form.hidden.security;
        let ssid = self.form.hidden.ssid.text().as_bytes().to_vec();
        let secret = if security == HiddenSecurity::Open {
            None
        } else {
            self.form.take_secret()
        };
        cx.world.secrets.net_connect_hidden(ssid, security, secret);
        self.form.close();
        self.page = Page::List;
        Vec::new()
    }

    fn state_action(&self, action: StateAction) -> Vec<Intent> {
        match action {
            StateAction::Copy => vec![Intent::CopyText(strings::ENABLE_COMMAND.to_owned())],
            StateAction::TurnOnWifi { hardware_off: true } => Vec::new(),
            StateAction::TurnOnWifi { .. } => {
                let mut intents = Vec::new();
                if self.airplane() {
                    intents.push(Self::helper(Req::NetSetAirplane { on: false }));
                }
                intents.push(Self::helper(Req::NetSetWifi { on: true }));
                intents
            }
            StateAction::TurnOffAirplane => vec![Self::helper(Req::NetSetAirplane { on: false })],
            StateAction::Rescan => vec![Self::helper(Req::NetScan)],
        }
    }
}

impl PanelPopup for NetworkPopup {
    fn id(&self) -> PopupId {
        PopupId::Network
    }

    fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        (POPUP_WIDTH, self.total_height(cx, lcx)).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = cx.theme;
        let mut frame = Frame::new(size);
        frame.fill((BACKGROUND, 0), frame.bounds(), theme.popup, [8.0; 4]);
        self.parts.borrow_mut().clear();
        self.focus.set(lcx.state.focused);
        let usable = !self.view.stale;
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        let width = size.w;
        let world_usable = self.usable(cx.world);
        let body = self.body(cx.world);
        let mut draw = Draw {
            frame: &mut frame,
            ctx,
            cx,
            now: lcx.now,
            usable,
        };
        match body {
            Body::Message(message, glyph, action) if !world_usable => {
                // No service: the card alone, centred.
                let placeholder = placeholder(&message, glyph, action);
                let content = placeholder.height(cx, lcx, width);
                let area = rect(0, ((size.h - content) / 2).max(0), width, content.min(size.h));
                let id = draw_placeholder(&mut draw, &placeholder, lcx, area);
                if let (Some(action), Some(button_rect)) = (action, id) {
                    let _ = button_rect;
                    self.note(Part::State(action), STATE_ACTION);
                }
            }
            body => {
                let mut y = 0;
                match self.page {
                    Page::Saved => self.saved_header(&mut draw, width, strings::SAVED_TITLE),
                    Page::Hidden => self.saved_header(&mut draw, width, strings::HIDDEN_TITLE),
                    Page::List => self.header(&mut draw, width),
                }
                y += HEADER_H;
                y = self.banners(&mut draw, y, width);
                let footer = self.page == Page::List;
                let card = self.card();
                let card_h = if card.is_some() { form::CARD_HEIGHT } else { 0 };
                let bottom = size.h - if footer { FOOTER_H } else { 0 };
                let viewport = rect(0, y, width, (bottom - card_h - y).max(0));
                if let Some((_, target)) = &card {
                    let area = rect(PAD, bottom - card_h + 4, width - 2 * PAD, card_h - 8);
                    for (widget, part) in
                        self.form
                            .draw_card(draw.frame, &draw.ctx, lcx.measure, cx, area, target, usable)
                    {
                        self.note(Part::Form(part), widget);
                    }
                }
                match (self.page, body) {
                    (Page::Saved, _) => self.saved_page(&mut draw, viewport, width),
                    (Page::Hidden, _) => {
                        let area = rect(0, y, width, form::HIDDEN_HEIGHT);
                        for (widget, part) in
                            self.form
                                .draw_hidden(draw.frame, &draw.ctx, lcx.measure, cx, area, usable)
                        {
                            self.note(Part::Form(part), widget);
                        }
                    }
                    (Page::List, Body::List(items)) => self.list_page(&mut draw, &items, viewport, width),
                    (Page::List, Body::Message(message, glyph, action)) => {
                        let placeholder = placeholder(&message, glyph, action);
                        let content = placeholder.height(cx, lcx, width);
                        let area = rect(
                            0,
                            y + ((viewport.size.h - content) / 2).max(0),
                            width,
                            content.min(viewport.size.h),
                        );
                        draw_placeholder(&mut draw, &placeholder, lcx, area);
                        if let Some(action) = action {
                            self.note(Part::State(action), STATE_ACTION);
                        }
                    }
                }
                if footer {
                    self.footer(&mut draw, bottom, width);
                }
            }
        }
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let Some(part) = self.parts.borrow().get(&widget).cloned() else {
            return Vec::new();
        };
        let left = matches!(
            how,
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            }
        );
        let enter = matches!(how, PanelActivation::Key(Activation::Enter));
        let space = matches!(how, PanelActivation::Key(Activation::Space));
        let pressed = left || enter || space;
        if let Part::Detail(value) = &part {
            return if matches!(
                how,
                PanelActivation::Click {
                    button: MouseButton::Right,
                    ..
                }
            ) {
                vec![Intent::CopyText(value.clone())]
            } else {
                Vec::new()
            };
        }
        if !pressed || self.view.stale {
            return Vec::new();
        }
        match part {
            Part::Wifi => {
                if self.hardware_off() || !self.wifi_present() {
                    return Vec::new();
                }
                let on = !self.wifi_on();
                let mut intents = Vec::new();
                if on && self.airplane() {
                    intents.push(Self::helper(Req::NetSetAirplane { on: false }));
                }
                intents.push(Self::helper(Req::NetSetWifi { on }));
                intents
            }
            Part::Airplane => vec![Self::helper(Req::NetSetAirplane { on: !self.airplane() })],
            Part::Rescan => vec![Self::helper(Req::NetScan)],
            Part::Settings | Part::RowSettings => vec![Intent::Action(Action::Spawn {
                command: Command::Argv(cx.config.network.settings_command.argv()),
                cwd: None,
                env: None,
            })],
            Part::Portal => self
                .status()
                .and_then(|status| status.portal_url.clone())
                .map(Intent::OpenUrl)
                .into_iter()
                .collect(),
            Part::SavedPage => {
                self.collapse();
                self.page = Page::Saved;
                Vec::new()
            }
            Part::Back => {
                self.collapse();
                self.form.close();
                self.page = Page::List;
                Vec::new()
            }
            Part::HiddenPage => {
                self.collapse();
                self.page = Page::Hidden;
                self.form.start_hidden();
                Vec::new()
            }
            Part::Form(FormPart::Connect) => {
                if self.page == Page::Hidden {
                    self.submit_hidden(cx)
                } else {
                    self.submit_card(cx)
                }
            }
            Part::Form(FormPart::Cancel) => self.cancel_card(),
            Part::Form(FormPart::Security(security)) => {
                self.form.hidden.security = security;
                Vec::new()
            }
            // Return in a field submits it; a click only focuses it (the host did).
            Part::Form(FormPart::Field | FormPart::Ssid) if enter => {
                if self.page == Page::Hidden {
                    self.submit_hidden(cx)
                } else {
                    self.submit_card(cx)
                }
            }
            Part::Form(FormPart::Field | FormPart::Ssid) => Vec::new(),
            Part::State(action) => self.state_action(action),
            Part::Row(id) => {
                if enter {
                    self.default_action(id)
                } else {
                    self.expand(id);
                    Vec::new()
                }
            }
            Part::Action(id) => self.default_action(id),
            Part::Auto(id) => match self.row_by_id(id).and_then(|row| row.known) {
                Some(known) => vec![Self::helper(Req::NetSetAutoconnect {
                    row: id,
                    on: !known.autoconnect,
                })],
                None => Vec::new(),
            },
            Part::Forget(id) => {
                if self.confirm == Some(id) {
                    self.confirm = None;
                    if self.expanded == Some(id) {
                        self.collapse();
                    }
                    vec![Self::helper(Req::NetForget { row: id })]
                } else {
                    self.confirm = Some(id);
                    Vec::new()
                }
            }
            Part::Keep => {
                self.confirm = None;
                Vec::new()
            }
            Part::Detail(_) => Vec::new(),
        }
    }

    fn key(&mut self, cx: &Cx<'_>, key: &UiKey) -> (bool, Vec<Intent>) {
        // Typing into a field is the field's.
        match self.form.key(self.focus.get(), key, cx.world.wall.mono) {
            FormKey::Used => return (true, Vec::new()),
            FormKey::Submit => {
                let intents = if self.page == Page::Hidden {
                    self.submit_hidden(cx)
                } else {
                    self.submit_card(cx)
                };
                return (true, intents);
            }
            FormKey::Unused => {}
        }
        match key.modified {
            Keysym::Escape => {
                // The innermost first: a password being asked for, then the rest.
                if self.card().is_some() {
                    return (true, self.cancel_card());
                }
                if self.page == Page::Hidden {
                    self.form.close();
                    self.page = Page::List;
                    return (true, Vec::new());
                }
                if self.confirm.take().is_some() {
                    return (true, Vec::new());
                }
                if self.expanded.is_some() {
                    self.collapse();
                    return (true, Vec::new());
                }
                if self.page == Page::Saved {
                    self.page = Page::List;
                    return (true, Vec::new());
                }
                (false, Vec::new())
            }
            Keysym::Delete | Keysym::KP_Delete => {
                let focused = self.focus.get();
                let row = focused.and_then(|focused| match self.parts.borrow().get(&focused) {
                    Some(Part::Row(id) | Part::Action(id) | Part::Auto(id) | Part::Forget(id)) => Some(*id),
                    _ => None,
                });
                match row.and_then(|id| self.row_by_id(id)) {
                    Some(row) if row.known.is_some() && !self.view.stale => {
                        if self.page == Page::List && self.expanded != Some(row.id) {
                            self.expand(row.id);
                        }
                        self.confirm = Some(row.id);
                        (true, Vec::new())
                    }
                    _ => (false, Vec::new()),
                }
            }
            _ => (false, Vec::new()),
        }
    }

    fn paste(&mut self, cx: &Cx<'_>, text: String) -> bool {
        self.form.paste(self.focus.get(), &text, cx.world.wall.mono)
    }

    fn focus_request(&mut self) -> Option<WidgetId> {
        self.form.take_focus_request()
    }

    fn keyboard(&self) -> KeyboardMode {
        self.keyboard
    }

    fn wall_wants(&self, _cx: &Cx<'_>) -> WallWants {
        // A password left in the field is zeroed after 30 s: the clock ticks while there is one.
        WallWants {
            seconds: self.form.counting(),
            at_unix_ms: None,
        }
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        self.form.expire(world.wall.mono)
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !NetView::concerns(world.changed) {
            return false;
        }
        let view = NetView::of(model);
        if self.view == view {
            return false;
        }
        // A prompt that arrived gets a fresh field with the keyboard; one that went (answered,
        // timed out, withdrawn) takes what was typed with it.
        let had = self.view.prompts.first().map(|prompt| prompt.id);
        let has = view.prompts.first().map(|prompt| prompt.id);
        if had != has {
            self.form.clear();
            if has.is_some() {
                self.form.focus_field();
                if self.page == Page::Hidden {
                    self.page = Page::List;
                }
            }
        }
        self.view = view;
        // The row that was expanded is gone (forgotten, out of range for good): collapse.
        if let Some(id) = self.expanded {
            if self.row_by_id(id).is_none() {
                self.collapse();
            }
        }
        if let Some(id) = self.confirm {
            if self.row_by_id(id).is_none() {
                self.confirm = None;
            }
        }
        true
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("network:popup")];
        let stale = self.view.stale;
        let mut push = |key: String, widget: WidgetId, label: Option<String>, state: AnchorState| {
            let mut spec = AnchorSpec::widget(key, widget).state(AnchorState { stale, ..state });
            if let Some(label) = label {
                spec = spec.label(label);
            }
            anchors.push(spec);
        };
        let world = cx.world;
        if !self.usable(world) {
            if let Body::Message(message, _, action) = self.body(world) {
                push(
                    "network:message".into(),
                    MESSAGE,
                    Some(message.headline.clone()),
                    AnchorState::default(),
                );
                if let Some(action) = action {
                    push(
                        action.anchor().into(),
                        STATE_ACTION,
                        Some(action.label().into()),
                        AnchorState::default(),
                    );
                }
            }
            return anchors;
        }
        if self.page == Page::Hidden {
            push(
                "network:back".into(),
                BACK,
                Some(strings::BACK.into()),
                AnchorState::default(),
            );
            push(
                "network:hidden:ssid".into(),
                form::SSID,
                Some(self.form.hidden.ssid.text().to_owned()),
                AnchorState::default(),
            );
            for (key, widget, security) in [
                ("open", form::SECURITY_OPEN, HiddenSecurity::Open),
                ("wpa", form::SECURITY_WPA, HiddenSecurity::WpaPsk),
                ("sae", form::SECURITY_SAE, HiddenSecurity::Sae),
            ] {
                push(
                    format!("network:hidden:security:{key}"),
                    widget,
                    None,
                    AnchorState {
                        selected: self.form.hidden.security == security,
                        ..AnchorState::default()
                    },
                );
            }
            if self.form.hidden.security != HiddenSecurity::Open {
                push(
                    "network:hidden:field".into(),
                    form::FIELD,
                    Some("•".repeat(self.form.chars())),
                    AnchorState::default(),
                );
            }
            push(
                "network:hidden:connect".into(),
                form::CONNECT,
                Some(strings::CONNECT.into()),
                AnchorState {
                    disabled: !self.form.hidden_ready(),
                    ..AnchorState::default()
                },
            );
            return anchors;
        }
        if self.page == Page::Saved {
            push(
                "network:back".into(),
                BACK,
                Some(strings::BACK.into()),
                AnchorState::default(),
            );
            for row in self.saved_rows() {
                let key = format!("network:saved:{}", row.id.0);
                push(
                    key.clone(),
                    part_of(ROW, row.id.0),
                    Some(row.name.clone()),
                    AnchorState::default(),
                );
                if let Some(known) = &row.known {
                    push(
                        format!("{key}:auto"),
                        part_of(AUTO, row.id.0),
                        None,
                        AnchorState {
                            selected: known.autoconnect,
                            ..AnchorState::default()
                        },
                    );
                }
                push(
                    format!("{key}:forget"),
                    part_of(FORGET, row.id.0),
                    Some(strings::FORGET.into()),
                    AnchorState::default(),
                );
                if self.confirm == Some(row.id) {
                    push(
                        format!("{key}:keep"),
                        part_of(KEEP, row.id.0),
                        Some(strings::KEEP.into()),
                        AnchorState::default(),
                    );
                }
            }
            return anchors;
        }
        if self.wifi_present() {
            push(
                "network:switch".into(),
                WIFI_SWITCH,
                None,
                AnchorState {
                    selected: self.wifi_on(),
                    disabled: self.hardware_off(),
                    ..AnchorState::default()
                },
            );
            push(
                "network:rescan".into(),
                RESCAN,
                None,
                AnchorState {
                    disabled: !self.wifi_on(),
                    selected: self.status().is_some_and(|status| status.scanning),
                    ..AnchorState::default()
                },
            );
        }
        if self.status().is_some_and(|status| status.rfkill.is_some()) {
            push(
                "network:airplane".into(),
                AIRPLANE,
                None,
                AnchorState {
                    selected: self.airplane(),
                    ..AnchorState::default()
                },
            );
        }
        if self.editor(cx) {
            push(
                "network:settings".into(),
                SETTINGS,
                Some(strings::SETTINGS.into()),
                AnchorState::default(),
            );
        }
        if self
            .status()
            .is_some_and(|status| status.portal_url.is_some() && status.connectivity == Connectivity::Portal)
        {
            push(
                "network:portal".into(),
                PORTAL,
                Some(strings::LOG_IN.into()),
                AnchorState::default(),
            );
        }
        match self.body(world) {
            Body::Message(message, _, action) => {
                push(
                    "network:message".into(),
                    MESSAGE,
                    Some(message.headline.clone()),
                    AnchorState::default(),
                );
                if let Some(action) = action {
                    push(
                        action.anchor().into(),
                        STATE_ACTION,
                        Some(action.label().into()),
                        AnchorState::default(),
                    );
                }
            }
            Body::List(items) => {
                let rows: Vec<NetRow> = items
                    .iter()
                    .filter_map(|item| match item {
                        Item::Row(row) => Some(NetRow::clone(row)),
                        _ => None,
                    })
                    .collect();
                for item in &items {
                    match item {
                        Item::Row(row) => self.row_anchors(&mut push, row, &rows, cx),
                        Item::Tail(message, _, action) => {
                            push(
                                "network:message".into(),
                                MESSAGE,
                                Some(message.headline.clone()),
                                AnchorState::default(),
                            );
                            if let Some(action) = action {
                                push(
                                    action.anchor().into(),
                                    STATE_ACTION,
                                    Some(action.label().into()),
                                    AnchorState::default(),
                                );
                            }
                        }
                        Item::Section(_) => {}
                    }
                }
                push(
                    "network:saved".into(),
                    SAVED,
                    Some(strings::SAVED_NETWORKS.into()),
                    AnchorState::default(),
                );
                push(
                    "network:hidden".into(),
                    HIDDEN,
                    Some(strings::HIDDEN_BUTTON.into()),
                    AnchorState::default(),
                );
            }
        }
        if let Some((_, target)) = self.card() {
            let status = if target.retry {
                strings::WRONG_PASSWORD_RETRY
            } else {
                strings::PASSWORD_ASK
            };
            push(
                "network:prompt".into(),
                form::TEXT,
                Some(format!("{} · {status}", strings::password_for(&target.name))),
                AnchorState {
                    selected: target.retry,
                    ..AnchorState::default()
                },
            );
            // The field's label is its dot count, never its text.
            push(
                "network:prompt:field".into(),
                form::FIELD,
                Some("•".repeat(self.form.chars())),
                AnchorState::default(),
            );
            push(
                "network:prompt:connect".into(),
                form::CONNECT,
                Some(strings::CONNECT.into()),
                AnchorState {
                    disabled: !target.rule.accepts(self.form.chars()),
                    ..AnchorState::default()
                },
            );
            push(
                "network:prompt:cancel".into(),
                form::CANCEL,
                Some(strings::CANCEL.into()),
                AnchorState::default(),
            );
        }
        anchors
    }

    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        self.form.close();
        self.open.set(false);
        Vec::new()
    }

    fn next_change(&self, now: Duration) -> Option<Duration> {
        // Only a connection being made animates; an idle popup repaints nothing.
        let connecting = self.view.rows.iter().any(|row| row.conn == ConnState::Activating);
        connecting.then(|| {
            let step = SPIN_STEP.as_millis();
            Duration::from_millis(((now.as_millis() / step + 1) * step) as u64)
        })
    }
}

impl NetworkPopup {
    fn row_anchors(
        &self,
        push: &mut impl FnMut(String, WidgetId, Option<String>, AnchorState),
        row: &NetRow,
        listed: &[NetRow],
        cx: &Cx<'_>,
    ) {
        let key = format!("network:row:{}", row.id.0);
        let device = self.device(row);
        let now = cx.now;
        let subtitle = strings::subtitle(row, device, now.unix_ms / 1000, now.utc_offset_s);
        let title = sort::display_name(row, listed, &self.view.devices);
        push(
            key.clone(),
            part_of(ROW, row.id.0),
            Some(format!("{title} · {subtitle}")),
            AnchorState {
                selected: row.conn == ConnState::Activated,
                open: self.expanded == Some(row.id),
                ..AnchorState::default()
            },
        );
        let (label, enabled) = self.action_of(row);
        push(
            format!("{key}:action"),
            part_of(ACTION, row.id.0),
            Some(label.into()),
            AnchorState {
                disabled: !enabled,
                ..AnchorState::default()
            },
        );
        if self.expanded == Some(row.id) {
            for (index, detail) in details::lines(row, device).iter().enumerate() {
                push(
                    format!("{key}:detail:{index}"),
                    part_of(DETAIL, row.id.0 * 64 + index as u64),
                    Some(format!("{}: {}", detail.label, detail.value)),
                    AnchorState::default(),
                );
            }
            match self.controls(row, cx) {
                Controls::Known => {
                    if let Some(known) = &row.known {
                        if self.confirm == Some(row.id) {
                            push(
                                format!("{key}:forget"),
                                part_of(FORGET, row.id.0),
                                Some(strings::FORGET.into()),
                                AnchorState::default(),
                            );
                            push(
                                format!("{key}:keep"),
                                part_of(KEEP, row.id.0),
                                Some(strings::KEEP.into()),
                                AnchorState::default(),
                            );
                        } else {
                            push(
                                format!("{key}:auto"),
                                part_of(AUTO, row.id.0),
                                None,
                                AnchorState {
                                    selected: known.autoconnect,
                                    ..AnchorState::default()
                                },
                            );
                            push(
                                format!("{key}:forget"),
                                part_of(FORGET, row.id.0),
                                Some(strings::FORGET.into()),
                                AnchorState::default(),
                            );
                        }
                    }
                }
                Controls::Settings => push(
                    format!("{key}:settings"),
                    part_of(ROW_SETTINGS, row.id.0),
                    Some(strings::SETTINGS.into()),
                    AnchorState::default(),
                ),
                Controls::None => {}
            }
        }
    }
}

/// Draws `placeholder` in `area` with its button as [`STATE_ACTION`].
fn draw_placeholder(
    draw: &mut Draw<'_, '_>,
    placeholder: &Placeholder,
    lcx: &mut LayoutCx<'_, '_>,
    area: Rect,
) -> Option<Rect> {
    placeholder.draw(draw.frame, draw.cx, lcx, area, MESSAGE, STATE_ACTION)
}

impl Drop for NetworkPopup {
    /// A popup that goes without a word (the panel off, a reload) stops the helper's scanning too.
    fn drop(&mut self) {
        self.open.set(false);
    }
}
