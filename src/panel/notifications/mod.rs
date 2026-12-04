//! Notifications (03 §6.6, UX §6, contract A15, A18): the bell on the bar, the history popup
//! above it, and the toasts in the corner at the bar's end ([`toasts`]).
//!
//! The helper owns `org.freedesktop.Notifications`, keeps the history and parses the markup
//! (A9); Skarn only shows what its replica holds and decides what toasts ([`rules`]). A
//! notification is drawn as a [`Card`], the same in the history and in a toast (P: "the exact same
//! way"): its app's icon, its app name, age and close button, the summary in bold, the body's
//! spans with their links, the picture on the right and the action buttons under it. A card is
//! built once when the model changes ([`Card::new`]) and laid out from it ([`CardLayout`]), so a
//! layout never touches the model.
//!
//! # The bell
//!
//! The history's count in `caption` next to the bell (none at 0, `negative` while a critical one
//! arrived since the history was last opened), the struck-out bell in `subtext` while Do Not
//! Disturb is on. A left click opens the history; a right or middle click toggles Do Not Disturb,
//! shown at once and confirmed when the helper's `Prefs` come back.
//!
//! # Ages
//!
//! The ages the history and the toasts show move with the wall clock, which ticks only at the
//! minute (A15): what shows ages asks for the instant its earliest label changes
//! ([`rules::next_label_change`]) and for seconds while a label shows them.

pub mod rules;
pub mod toasts;

use std::{cell::RefCell, collections::BTreeMap, sync::Arc, time::Duration};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{Domain, IconRef, NotifAction, NotifId, Notification, Req, Service, Urgency},
};
use smithay::{
    input::pointer::CursorIcon,
    utils::{Logical, Size},
};

use super::{
    bar::{BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PanelActivation, PanelPopup, PopupId, World},
    core::{images, model::PanelModel, ReplyTarget},
    desk::DeskView,
    host::{AnchorSpec, AnchorState, MouseButton, Veil, WallWants},
    strings,
    theme::{PanelText, PanelTheme},
};
use crate::{
    decor::{buttons::Glyph, IconSource, Rgba},
    panel::core::launch::url_allowed,
    ui::{
        kit::{
            layout::LayoutCx,
            measure::TextMeasure,
            rect, widget_id,
            widgets::{
                button,
                row::{
                    panel_button, panel_button_anim, ButtonContent, Label, PanelButton, PANEL_GLYPH_GAP, PANEL_PADDING,
                },
                scroll_view, ButtonKind, Ctx,
            },
            Align, Font, Frame, HitOpts, ImageKey, ImageStyle, Rect, RichText, TextStyle, Theme, WidgetId,
        },
        Activation,
    },
};

// ---- the card -----------------------------------------------------------------------------

/// Room inside a card.
const PAD: i32 = 10;
/// The app's icon.
const ICON: i32 = 32;
/// Between the icon and the text, and the text and the picture.
const GAP: i32 = 10;
/// The notification's picture (03 §6.6.3: 48 px, radius 4).
const IMAGE: i32 = 48;
/// The close button's square.
const CLOSE: i32 = 18;
/// Between the first row and the summary.
const ROW_GAP: i32 = 4;
/// Between the summary and the body.
const BODY_GAP: i32 = 2;
/// An action button's height (tile style, 28 px) and the room around its label.
const ACTION_HEIGHT: i32 = 28;
const ACTION_PADDING: i32 = 12;
/// Between action buttons, and above their rows.
const ACTION_GAP: i32 = 6;
const ACTIONS_ABOVE: i32 = 8;
/// Between the age and what is next to it.
const AGE_GAP: i32 = 6;
/// The widest age label (four characters of the monospaced panel font), so a label that ticks
/// never moves the app name.
const AGE_TEMPLATE: &str = "000d";
/// The summary's lines.
const SUMMARY_LINES: u16 = 2;
/// The body's lines: in the history, and in a toast.
pub const HISTORY_BODY_LINES: u16 = 8;
pub const TOAST_BODY_LINES: u16 = 4;
/// The corner radius of a history card.
const CARD_RADIUS: f32 = 6.0;
/// The icon when nothing names one (the port's `NotifEntry.qml`).
const FALLBACK_ICON: &str = "dialog-information";

/// What shows as a card's icon (03 §6.6.3's order, [`card_icon`]).
#[derive(Clone, Debug, PartialEq)]
pub enum CardIcon {
    /// A theme icon or a window's icon, looked up off the main thread.
    Theme(IconSource),
    /// A picture the helper decoded.
    Image(ImageKey),
}

/// Who sent a notification, as far as [`Card::veiled`] goes by it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardSender {
    /// The sender's process and its ancestors' (the helper reads them; unforgeable).
    pub pids: Vec<u32>,
    /// Its desktop entry, when it named one.
    pub desktop_entry: Option<String>,
    /// The application name it gave, as it gave it.
    pub app_name: String,
}

/// A notification as its card shows it (see the module documentation).
#[derive(Clone, Debug, PartialEq)]
pub struct Card {
    pub id: NotifId,
    pub app_name: String,
    /// Who sent it, for [`Card::veiled`].
    pub sender: CardSender,
    pub icon: CardIcon,
    pub summary: Arc<RichText>,
    pub body: Arc<RichText>,
    /// The body's link targets, which its spans index.
    pub links: Vec<String>,
    /// The buttons (never the default action, C17).
    pub actions: Vec<NotifAction>,
    /// A click anywhere on it invokes its default action ([`rules::card_clickable`]).
    pub clickable: bool,
    pub critical: bool,
    /// Its sender is still there: its actions work.
    pub alive: bool,
    pub image: Option<ImageKey>,
    pub received_unix_ms: i64,
    pub transient: bool,
}

impl Card {
    /// The card of `notification`, its icon found in `model` and `desk`.
    pub fn new(notification: &Notification, model: &PanelModel, desk: &DeskView) -> Card {
        let app_name = if notification.app_name.trim().is_empty() {
            strings::NOTIFICATION.to_owned()
        } else {
            notification.app_name.clone()
        };
        Card {
            id: notification.id,
            app_name,
            sender: CardSender {
                pids: notification.sender_pids.clone(),
                desktop_entry: notification.desktop_entry.as_ref().map(|entry| entry.0.clone()),
                app_name: notification.app_name.trim().to_owned(),
            },
            icon: card_icon(notification, model, desk),
            summary: Arc::new(RichText::plain(notification.summary.clone())),
            body: Arc::new(RichText::from(&notification.body)),
            links: notification.body.links.clone(),
            actions: notification.actions.clone(),
            clickable: rules::card_clickable(notification),
            critical: notification.urgency == Urgency::Critical,
            alive: notification.alive,
            image: notification.image.map(images::key),
            received_unix_ms: notification.received_unix_ms,
            transient: notification.transient,
        }
    }

    /// Whether screen captures must not show it ([`crate::capture::shield`]): it comes from a
    /// window marked "no screen cast". By the sender's process first, which is that window's or
    /// a parent of it (as [`card_icon`] finds a notification's window), then by the application:
    /// a desktop entry or an application name that is the window's application id, whatever the
    /// case. Asked when a capture paints the card, against the windows as they are then: a mark
    /// set after the notification came still covers it, and one lifted uncovers it.
    pub fn veiled(&self, desk: &DeskView) -> bool {
        let same = |app_id: &str, name: &str| !name.is_empty() && app_id.eq_ignore_ascii_case(name);
        desk.windows.iter().filter(|window| window.no_screencast).any(|window| {
            window.pid.is_some_and(|pid| self.sender.pids.contains(&pid))
                || self.sender.desktop_entry.as_deref().is_some_and(|entry| same(&window.app_id, entry))
                || same(&window.app_id, &self.sender.app_name)
        })
    }

    /// Its widgets (the same in the history and in a toast: each is its own surface).
    fn widget(&self, part: &str) -> WidgetId {
        widget_id(&format!("notification/{}/{part}", self.id.0))
    }

    pub fn card_widget(&self) -> WidgetId {
        self.widget("card")
    }

    pub fn close_widget(&self) -> WidgetId {
        self.widget("close")
    }

    pub(crate) fn age_widget(&self) -> WidgetId {
        self.widget("age")
    }

    pub fn action_widget(&self, key: &str) -> WidgetId {
        self.widget(&format!("action/{key}"))
    }

    pub fn link_widget(&self, link: u16) -> WidgetId {
        self.widget(&format!("link/{link}"))
    }

    /// What `widget` of this card is.
    pub fn part_of(&self, widget: WidgetId) -> Option<CardPart> {
        if widget == self.card_widget() {
            return Some(CardPart::Card);
        }
        if widget == self.close_widget() {
            return Some(CardPart::Close);
        }
        if let Some(action) = self
            .actions
            .iter()
            .find(|action| self.action_widget(&action.key) == widget)
        {
            return Some(CardPart::Action(action.key.clone()));
        }
        (0..self.links.len().min(usize::from(u16::MAX)) as u16)
            .find(|link| self.link_widget(*link) == widget)
            .and_then(|link| self.links.get(usize::from(link)).cloned())
            .map(CardPart::Link)
    }

    /// Its age label at `now_unix_ms`.
    pub fn age(&self, now_unix_ms: i64) -> String {
        rules::age_label(now_unix_ms, self.received_unix_ms)
    }

    /// What its age label asks of the wall clock at `now_unix_ms` (A15).
    pub fn wall_wants(&self, now_unix_ms: i64) -> WallWants {
        WallWants {
            seconds: rules::shows_seconds(now_unix_ms, self.received_unix_ms),
            at_unix_ms: Some(rules::next_label_change(now_unix_ms, self.received_unix_ms)),
        }
    }

    /// Its anchors (04 §2.2), keyed `prefix:<id>`: the card itself (in a toast the surface, which
    /// comes first so the toast's kind is its key, L31), its age, close button and actions.
    pub fn anchors(&self, prefix: &str, surface: bool, now_unix_ms: i64, stale: bool) -> Vec<AnchorSpec> {
        let key = format!("{prefix}:{}", self.id.0);
        let summary = self.summary.to_plain();
        let whole = if surface {
            AnchorSpec::surface(key.clone())
        } else {
            AnchorSpec::widget(key.clone(), self.card_widget())
        };
        let disabled = !self.alive || stale;
        let mut anchors = vec![
            whole.label(summary),
            AnchorSpec::widget(format!("{key}:age"), self.age_widget()).label(self.age(now_unix_ms)),
            AnchorSpec::widget(format!("{key}:close"), self.close_widget()),
        ];
        anchors.extend(self.actions.iter().map(|action| {
            AnchorSpec::widget(format!("{key}:action:{}", action.key), self.action_widget(&action.key))
                .label(action.label.clone())
                .state(AnchorState {
                    disabled,
                    ..AnchorState::default()
                })
        }));
        anchors
    }
}

/// A part of a card the user acted on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardPart {
    Card,
    Close,
    Action(String),
    /// A link of the body, by its target.
    Link(String),
}

/// What a click on `part` of `card` asks for (03 §6.6.3): the default action or an action is
/// invoked; a link opens (only `http`, `https` and `mailto`); the close button or a middle click
/// dismisses. `None` for nothing (a card without a default action, a dead sender's action, a
/// link of another scheme). `stale` (the helper restarted) disables the actions.
pub fn click(card: &Card, part: &CardPart, how: PanelActivation, stale: bool) -> Option<CardClick> {
    let left = matches!(
        how,
        PanelActivation::Click {
            button: MouseButton::Left,
            ..
        } | PanelActivation::Key(Activation::Enter | Activation::Space)
    );
    let middle = matches!(
        how,
        PanelActivation::Click {
            button: MouseButton::Middle,
            ..
        }
    );
    let live = card.alive && !stale;
    match part {
        _ if middle => Some(CardClick::Dismiss),
        CardPart::Close if left => Some(CardClick::Dismiss),
        CardPart::Card if left && card.clickable && live => Some(CardClick::Invoke("default".into())),
        CardPart::Action(key) if left && live => Some(CardClick::Invoke(key.clone())),
        CardPart::Link(url) if left && url_allowed(url) => Some(CardClick::Open(url.clone())),
        _ => None,
    }
}

/// What a click on a card does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardClick {
    /// Invokes the action of this key (`"default"`: the notification itself).
    Invoke(String),
    /// Opens this link.
    Open(String),
    /// Dismisses (the history) or hides (a toast) the notification.
    Dismiss,
}

/// The icon of `notification` (03 §6.6.3): the window whose pid is the sender's or one of its
/// ancestors' (unforgeable), the desktop entry's icon, an app whose name or id is the app name
/// (case-insensitively), the sender's own `app_icon`, else `dialog-information`.
pub fn card_icon(notification: &Notification, model: &PanelModel, desk: &DeskView) -> CardIcon {
    for pid in &notification.sender_pids {
        if let Some(window) = desk.windows.iter().find(|window| window.pid == Some(*pid)) {
            return CardIcon::Theme(IconSource {
                name: window.icon.name.clone(),
                app_id: window.app_id.clone(),
                ..IconSource::default()
            });
        }
    }
    let entry = notification
        .desktop_entry
        .as_ref()
        .and_then(|id| model.app(id))
        .and_then(|app| icon_of(&app.icon));
    if let Some(icon) = entry {
        return icon;
    }
    let name = notification.app_name.trim();
    let by_name = (!name.is_empty())
        .then(|| {
            model
                .apps()
                .find(|app| app.name.eq_ignore_ascii_case(name) || app.id.0.eq_ignore_ascii_case(name))
        })
        .flatten()
        .and_then(|app| icon_of(&app.icon));
    by_name
        .or_else(|| icon_of(&notification.app_icon))
        .unwrap_or_else(|| theme_icon(FALLBACK_ICON))
}

/// The card icon of an icon reference, if it names one.
fn icon_of(icon: &IconRef) -> Option<CardIcon> {
    match icon {
        IconRef::None => None,
        IconRef::Name(name) if name.trim().is_empty() => None,
        IconRef::Name(name) => Some(theme_icon(name)),
        IconRef::Image(id) => Some(CardIcon::Image(images::key(*id))),
    }
}

fn theme_icon(name: &str) -> CardIcon {
    CardIcon::Theme(IconSource {
        name: Some(name.to_owned()),
        ..IconSource::default()
    })
}

/// Where the parts of a card go, card-local (see [`CardLayout::new`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardLayout {
    pub size: Size<i32, Logical>,
    icon: Rect,
    app: Rect,
    age: Rect,
    close: Rect,
    summary: Rect,
    body: Rect,
    image: Option<Rect>,
    actions: Vec<Rect>,
    /// The body's links: each box of each link, with the link.
    links: Vec<(u16, Rect)>,
}

/// The fonts a card is drawn in.
#[derive(Clone, Copy, Debug)]
struct CardFonts {
    caption: Font,
    strong: Font,
    /// The action buttons' labels, as the kit's button draws them.
    button: Font,
}

impl CardFonts {
    fn of(theme: &PanelTheme, kit: &Theme) -> CardFonts {
        CardFonts {
            caption: theme.font(PanelText::Caption),
            strong: theme.font(PanelText::Strong),
            button: kit.font(TextStyle::Strong),
        }
    }
}

impl CardLayout {
    /// `card` laid out `width` wide with at most `body_lines` of body: a 32 px icon on the left;
    /// to its right the app name, the age and the close button on the first row, the summary
    /// (two lines) and the body under it, the picture on the right; the action buttons in
    /// wrapping rows under all of it.
    pub fn new(
        card: &Card,
        width: i32,
        body_lines: u16,
        measure: &mut TextMeasure<'_>,
        theme: &PanelTheme,
        kit: &Theme,
    ) -> CardLayout {
        let fonts = CardFonts::of(theme, kit);
        let line = |font: Font| crate::ui::kit::text::line_height(font);
        let row = line(fonts.caption).max(CLOSE);
        let x0 = PAD + ICON + GAP;
        let right = (width - PAD).max(x0);
        let close = rect(right - CLOSE, PAD + (row - CLOSE) / 2, CLOSE, CLOSE);
        let age_w = measure.width(AGE_TEMPLATE, fonts.caption);
        let age = rect(close.loc.x - AGE_GAP - age_w, PAD, age_w, row);
        let app = rect(x0, PAD, (age.loc.x - AGE_GAP - x0).max(0), row);
        let image = card
            .image
            .map(|_| rect(right - IMAGE, PAD + row + ROW_GAP, IMAGE, IMAGE));
        let text_right = image.map_or(right, |image| image.loc.x - GAP);
        let text_w = (text_right - x0).max(1);

        let mut y = PAD + row + ROW_GAP;
        let summary_h = measure
            .paragraph(&card.summary, fonts.strong, text_w, SUMMARY_LINES)
            .height;
        let summary = rect(x0, y, text_w, summary_h);
        y += summary_h;
        let mut body = rect(x0, y, text_w, 0);
        let mut links = Vec::new();
        if !card.body.is_blank() {
            y += BODY_GAP;
            let metrics = measure.paragraph(&card.body, fonts.caption, text_w, body_lines);
            body = rect(x0, y, text_w, metrics.height);
            // The paragraph's links are relative to its top-left corner (KIT.2).
            links = metrics
                .links
                .iter()
                .map(|link| {
                    let mut r = link.rect;
                    r.loc += body.loc;
                    (link.link, r)
                })
                .collect();
            y += metrics.height;
        }
        let mut bottom = y.max(PAD + ICON);
        if let Some(image) = image {
            bottom = bottom.max(image.loc.y + image.size.h);
        }

        let mut actions = Vec::new();
        if !card.actions.is_empty() {
            let (mut x, mut top) = (x0, bottom + ACTIONS_ABOVE);
            for action in &card.actions {
                let w = (measure.width(&action.label, fonts.button) + 2 * ACTION_PADDING).min(right - x0);
                if x > x0 && x + w > right {
                    x = x0;
                    top += ACTION_HEIGHT + ACTION_GAP;
                }
                actions.push(rect(x, top, w, ACTION_HEIGHT));
                x += w + ACTION_GAP;
            }
            bottom = top + ACTION_HEIGHT;
        }
        CardLayout {
            size: (width, bottom + PAD).into(),
            icon: rect(PAD, PAD, ICON, ICON),
            app,
            age,
            close,
            summary,
            body,
            image,
            actions,
            links,
        }
    }
}

/// What a card is drawn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardKind {
    /// A card of the history, on the popup: `card` fill, radius 6.
    History,
    /// A toast: the card is the surface, on `popup` fill.
    Toast,
}

/// How a card is drawn: its kind, the time its age is for, and whether the helper is stale.
#[derive(Clone, Copy, Debug)]
pub struct CardDraw<'a> {
    pub kind: CardKind,
    pub now_unix_ms: i64,
    pub stale: bool,
    pub theme: &'a PanelTheme,
}

/// Draws `card` laid out as `laid` with its top-left corner at `origin` (frame coordinates).
pub fn draw_card(
    frame: &mut Frame,
    ctx: &Ctx<'_>,
    card: &Card,
    laid: &CardLayout,
    origin: smithay::utils::Point<i32, Logical>,
    how: &CardDraw<'_>,
) {
    let theme = how.theme;
    let fonts = CardFonts::of(theme, ctx.theme);
    let at = |mut r: Rect| {
        r.loc += origin;
        r
    };
    let id = card.card_widget();
    let whole = Rect::new(origin, laid.size);
    let (fill, radius) = match how.kind {
        CardKind::History => (theme.card, CARD_RADIUS),
        CardKind::Toast => (theme.popup, 8.0),
    };
    frame.fill((id, 0), whole, fill, [radius; 4]);
    let live = card.alive && !how.stale;
    let hovered = ctx.state.hover == Some(id) && card.clickable && live;
    frame.fill(
        (id, 1),
        whole,
        if hovered {
            theme.card_hover
        } else {
            Rgba::rgba(0, 0, 0, 0)
        },
        [radius; 4],
    );
    if card.critical {
        // A 1 px `negative` edge (03 §6.6.3), as four lines: the card is translucent, so a ring
        // behind it would show through.
        let (x, y, w, h) = (whole.loc.x, whole.loc.y, whole.size.w, whole.size.h);
        let edges = [
            rect(x, y, w, 1),
            rect(x, y + h - 1, w, 1),
            rect(x, y, 1, h),
            rect(x + w - 1, y, 1, h),
        ];
        for (part, edge) in (2u8..).zip(edges) {
            frame.fill((id, part), edge, theme.negative, [0.0; 4]);
        }
    }
    // The whole card takes the pointer (a toast is paused while it is on it); its parts are in
    // front of it.
    let cursor = if card.clickable && live {
        CursorIcon::Pointer
    } else {
        CursorIcon::Default
    };
    frame.hit_with(id, whole, cursor, HitOpts::default());

    match &card.icon {
        CardIcon::Theme(source) => frame.icon((id, 6), at(laid.icon), source),
        CardIcon::Image(key) => frame.image(
            (id, 6),
            at(laid.icon),
            *key,
            ImageStyle {
                fit: crate::ui::kit::Fit::Contain,
                ..ImageStyle::default()
            },
        ),
    }
    frame.text(
        (id, 7),
        at(laid.app),
        &card.app_name,
        fonts.caption,
        theme.subtext,
        Align::Start,
    );
    frame.text(
        (card.age_widget(), 0),
        at(laid.age),
        &card.age(how.now_unix_ms),
        fonts.caption,
        theme.subtext,
        Align::End,
    );
    let close = card.close_widget();
    let close_colour = if ctx.state.hover == Some(close) {
        theme.negative
    } else {
        theme.subtext
    };
    frame.glyph(
        (close, 0),
        at(crate::ui::kit::inset(laid.close, 3)),
        Glyph::Close,
        close_colour,
    );
    frame.hit(close, at(laid.close), CursorIcon::Pointer);

    frame.paragraph(
        (id, 8),
        at(laid.summary),
        &card.summary,
        fonts.strong,
        theme.text,
        theme.accent,
        SUMMARY_LINES,
        Align::Start,
    );
    if laid.body.size.h > 0 {
        let lines = (laid.body.size.h / crate::ui::kit::text::line_height(fonts.caption)).clamp(1, 64) as u16;
        frame.paragraph(
            (id, 9),
            at(laid.body),
            &card.body,
            fonts.caption,
            theme.subtext,
            theme.accent,
            lines,
            Align::Start,
        );
        for (link, r) in &laid.links {
            let allowed = card.links.get(usize::from(*link)).is_some_and(|url| url_allowed(url));
            if allowed {
                frame.hit(card.link_widget(*link), at(*r), CursorIcon::Pointer);
            }
        }
    }
    if let (Some(image), Some(key)) = (laid.image, card.image) {
        frame.image(
            (id, 10),
            at(image),
            key,
            ImageStyle {
                radii: [4.0; 4],
                // Its slot shows until the picture is there (evicted, still uploading).
                placeholder: Some(theme.card),
                ..ImageStyle::default()
            },
        );
    }
    for (action, r) in card.actions.iter().zip(&laid.actions) {
        button(
            frame,
            ctx,
            card.action_widget(&action.key),
            at(*r),
            &action.label,
            ButtonKind::Secondary,
            live,
        );
    }
}

/// The history's cards of `model`, newest first (transient ones only toast, A18).
pub fn history(model: &PanelModel, desk: &DeskView) -> Vec<Arc<Card>> {
    let mut shown: Vec<&Notification> = model.notifications().filter(|n| rules::in_history(n)).collect();
    shown.sort_by_key(|n| std::cmp::Reverse((n.received_unix_ms, n.id)));
    shown.into_iter().map(|n| Arc::new(Card::new(n, model, desk))).collect()
}

/// The domains a notification's card is drawn from.
fn affects_cards(world: &World) -> bool {
    world
        .changed
        .intersects(DomainSet::NOTIFICATIONS | DomainSet::PREFS | DomainSet::APPS)
}

/// Whether Do Not Disturb is on, as the helper last said.
fn dnd_of(model: &PanelModel) -> bool {
    model.prefs().is_some_and(|prefs| prefs.dnd)
}

// ---- the bell -----------------------------------------------------------------------------

/// The bell's widget.
pub const BELL: WidgetId = widget_id("bar/notifications");
/// The bell (`nf-fa-bell`) and the struck-out bell (`nf-fa-bell_slash`), as the port's.
const BELL_GLYPH: &str = "\u{f0f3}";
const BELL_OFF_GLYPH: &str = "\u{f1f6}";

/// The bell on the bar and what it opens (see the module documentation).
#[derive(Debug, Default)]
pub struct Notifications {
    /// The history, newest first.
    cards: Vec<Arc<Card>>,
    dnd: bool,
    /// The helper restarted and has not sent the notifications again.
    stale: bool,
    /// The newest notification the history showed when it was last opened: a critical one after
    /// it is unread.
    seen: Option<NotifId>,
}

impl Notifications {
    fn count(&self) -> usize {
        self.cards.len()
    }

    /// A critical notification arrived since the history was last opened.
    fn critical_unread(&self) -> bool {
        self.cards
            .iter()
            .any(|card| card.critical && self.seen.map_or(true, |seen| card.id > seen))
    }

    /// What the bell shows, to tell whether a change of the model changed it.
    fn shown(&self) -> (usize, bool, bool, bool) {
        (self.count(), self.critical_unread(), self.dnd, self.stale)
    }

    /// The count's text: the number, or nothing at 0.
    fn caption(&self) -> String {
        match self.count() {
            0 => String::new(),
            n => n.to_string(),
        }
    }
}

impl Component for Notifications {
    fn slot(&self) -> Slot {
        Slot::Notifications
    }

    fn bar_item(&self, cx: &Cx<'_>, measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        if !cx.config.notifications.enable {
            return None;
        }
        // 12 + glyph + (4 + the count) + 12 (03 §6.1), the count measured from its digits as
        // zeros so the bell keeps its width while the count stays as long.
        let glyph = cx.theme.font(PanelText::Glyph).size.round() as i32;
        let caption = self.caption();
        // In a column the count goes under the bell: as long as the two lines.
        if cx.theme.bar_vertical() && !caption.is_empty() {
            let fonts = [cx.theme.font(PanelText::Glyph), cx.theme.font(PanelText::Caption)];
            return Some(BarItem::Fixed(super::bar::stacked_length(fonts)));
        }
        let count = if caption.is_empty() {
            0
        } else {
            let template = super::bar::digits_template(&caption);
            PANEL_GLYPH_GAP + measure.width(&template, cx.theme.font(PanelText::Caption))
        };
        Some(BarItem::Fixed(PANEL_PADDING + glyph + count + PANEL_PADDING))
    }

    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>) {
        let theme = cx.theme;
        let glyph = if self.dnd {
            Label::new(BELL_OFF_GLYPH, theme.font(PanelText::Glyph)).color(theme.subtext)
        } else {
            Label::new(BELL_GLYPH, theme.font(PanelText::Glyph))
        };
        let caption = self.caption();
        let mut count = Label::new(&caption, theme.font(PanelText::Caption));
        if self.critical_unread() {
            count = count.color(theme.negative);
        }
        let content = if caption.is_empty() {
            ButtonContent::Glyph(glyph)
        } else {
            ButtonContent::GlyphCaption { glyph, caption: count }
        };
        let mut button = PanelButton {
            open: cx.open == Some(BELL),
            opts: HitOpts {
                tooltip: true,
                ..HitOpts::default()
            },
            vertical: paint.vertical,
            ..PanelButton::default()
        };
        let ctx = Ctx {
            theme: paint.kit,
            state: paint.state,
        };
        button.level = Some(panel_button_anim(paint.anim, &ctx, BELL, &button, paint.now));
        panel_button(paint.frame, &ctx, BELL, place.rect, &content, &button);
    }

    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        if !cx.config.notifications.enable {
            return Vec::new();
        }
        vec![AnchorSpec::widget("notifications", BELL)
            .label(self.count().to_string())
            .state(AnchorState {
                open: cx.open == Some(BELL),
                // Do Not Disturb is on (PN-18).
                selected: self.dnd,
                stale: self.stale,
                ..AnchorState::default()
            })]
    }

    fn owns(&self, widget: WidgetId) -> bool {
        widget == BELL
    }

    fn activate(&mut self, cx: &Cx<'_>, _widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        match how {
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } => vec![Intent::TogglePopup {
                id: PopupId::Notifications,
                output: cx.output.to_owned(),
            }],
            PanelActivation::Click {
                button: MouseButton::Right | MouseButton::Middle,
                ..
            } if !self.stale && cx.world.handled_elsewhere(Service::Notifications).is_none() => {
                // Shown at once; the helper's `Prefs` confirm it.
                self.dnd = !self.dnd;
                vec![Intent::Helper {
                    body: Req::SetDnd { on: self.dnd },
                    target: ReplyTarget::None,
                }]
            }
            _ => Vec::new(),
        }
    }

    fn tooltip(&self, cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        if let Some(elsewhere) = cx.world.handled_elsewhere(Service::Notifications) {
            return Some(elsewhere.to_owned());
        }
        Some(if self.dnd {
            strings::DO_NOT_DISTURB.to_owned()
        } else {
            strings::notifications_tooltip(self.count())
        })
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !affects_cards(world) {
            return false;
        }
        let before = self.shown();
        self.cards = history(model, &world.desk);
        self.dnd = dnd_of(model);
        self.stale = model.domain(Domain::Notifications).stale;
        self.shown() != before
    }

    fn popup(&mut self, id: &PopupId, cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        if *id != PopupId::Notifications || !cx.config.notifications.enable {
            return None;
        }
        // Everything there is has been seen once the history shows it.
        self.seen = self.cards.iter().map(|card| card.id).max().or(self.seen);
        Some(Box::new(HistoryPopup {
            cards: self.cards.clone(),
            dnd: self.dnd,
            stale: self.stale,
            heights: RefCell::default(),
            ages: self.cards.iter().map(|card| card.age(cx.now.unix_ms)).collect(),
        }))
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        (*id == PopupId::Notifications).then_some(BELL)
    }
}

// ---- the history popup --------------------------------------------------------------------

/// The history's width (03 §6.6.3) and the most its list shows before it scrolls.
pub const HISTORY_WIDTH: i32 = 400;
const HISTORY_LIST_MAX: i32 = 640;
/// Room inside the popup, the header's height, and what separates the header, the list and the
/// cards.
const POPUP_PAD: i32 = 12;
const HEADER: i32 = 32;
const HEADER_GAP: i32 = 10;
const CARD_GAP: i32 = 8;
/// The empty history's line.
const EMPTY: i32 = 48;
/// The header's buttons.
const HEADER_BUTTON: i32 = 28;

const LIST: WidgetId = widget_id("notifications/list");
const DND: WidgetId = widget_id("notifications/dnd");
/// The toggle's `card_active` behind the button while Do Not Disturb is on.
const DND_ON: WidgetId = widget_id("notifications/dnd/on");
const CLEAR: WidgetId = widget_id("notifications/clear");
const TITLE: WidgetId = widget_id("notifications/title");

/// What screen captures must not show of the history: the cards that come from a window marked
/// "no screen cast" ([`Card::veiled`]), each where it is drawn (one scrolled out of view veils
/// nothing).
pub fn history_veil(cards: &[Arc<Card>], desk: &DeskView) -> Veil {
    let veiled: Vec<WidgetId> = cards
        .iter()
        .filter(|card| card.veiled(desk))
        .map(|card| card.card_widget())
        .collect();
    if veiled.is_empty() {
        Veil::None
    } else {
        Veil::Widgets(veiled)
    }
}

/// The history popup (03 §6.6.3): the header with Do Not Disturb and Clear, then the cards,
/// newest first, scrolling past 640 px.
#[derive(Debug)]
pub struct HistoryPopup {
    cards: Vec<Arc<Card>>,
    dnd: bool,
    stale: bool,
    /// Each card's height at a width and font size, measured once with the fonts loaded: a
    /// layout draws only the cards that show but needs every height for the scroll.
    heights: RefCell<BTreeMap<NotifId, (i32, u32, i32)>>,
    /// The age labels at the last tick, to tell whether a tick changed the popup.
    ages: Vec<String>,
}

impl HistoryPopup {
    /// The cards' width in a popup `width` wide.
    fn card_width(width: i32) -> i32 {
        (width - 2 * POPUP_PAD).max(1)
    }

    /// The height of `card` at `width` (see [`HistoryPopup::heights`]).
    fn height(&self, card: &Card, width: i32, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> i32 {
        let size = (cx.theme.font_size * 64.0) as u32;
        if let Some((w, s, h)) = self.heights.borrow().get(&card.id) {
            if (*w, *s) == (width, size) {
                return *h;
            }
        }
        let laid = CardLayout::new(card, width, HISTORY_BODY_LINES, lcx.measure, cx.theme, lcx.theme);
        if !lcx.measure.provisional() {
            self.heights.borrow_mut().insert(card.id, (width, size, laid.size.h));
        }
        laid.size.h
    }

    /// The list's content height.
    fn list_height(&self, width: i32, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> i32 {
        if self.cards.is_empty() {
            return EMPTY;
        }
        let cards: i32 = self.cards.iter().map(|card| self.height(card, width, cx, lcx)).sum();
        cards + CARD_GAP * (self.cards.len() as i32 - 1)
    }

    /// The card showing `widget`, and what part of it.
    fn part(&self, widget: WidgetId) -> Option<(&Card, CardPart)> {
        self.cards
            .iter()
            .find_map(|card| card.part_of(widget).map(|part| (card.as_ref(), part)))
    }

    /// The header's buttons: Do Not Disturb, then Clear when there is something to clear.
    fn header_buttons(
        &self,
        width: i32,
        measure: &mut TextMeasure<'_>,
        kit: &Theme,
    ) -> Vec<(WidgetId, Rect, &'static str)> {
        let font = kit.font(TextStyle::Strong);
        let mut buttons = vec![(DND, strings::DO_NOT_DISTURB)];
        if !self.cards.is_empty() {
            buttons.push((CLEAR, strings::CLEAR));
        }
        let mut right = width - POPUP_PAD;
        let mut out = Vec::new();
        for (id, label) in buttons.into_iter().rev() {
            let w = measure.width(label, font) + 2 * ACTION_PADDING;
            let r = rect(right - w, POPUP_PAD + (HEADER - HEADER_BUTTON) / 2, w, HEADER_BUTTON);
            right = r.loc.x - ACTION_GAP;
            out.push((id, r, label));
        }
        out.reverse();
        out
    }
}

impl PanelPopup for HistoryPopup {
    fn id(&self) -> PopupId {
        PopupId::Notifications
    }

    fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        let list = self.list_height(Self::card_width(HISTORY_WIDTH), cx, lcx);
        let h = POPUP_PAD + HEADER + HEADER_GAP + list.min(HISTORY_LIST_MAX) + POPUP_PAD;
        (HISTORY_WIDTH, h).into()
    }

    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let theme = cx.theme;
        let mut frame = Frame::new(size);
        let ctx = Ctx {
            theme: lcx.theme,
            state: lcx.state,
        };
        frame.fill((LIST, 0), frame.bounds(), theme.popup, [8.0; 4]);

        // The header.
        let buttons = self.header_buttons(size.w, lcx.measure, lcx.theme);
        let title_right = buttons
            .first()
            .map_or(size.w - POPUP_PAD, |(_, r, _)| r.loc.x - ACTION_GAP);
        frame.text(
            (TITLE, 0),
            rect(POPUP_PAD, POPUP_PAD, (title_right - POPUP_PAD).max(0), HEADER),
            strings::NOTIFICATIONS,
            theme.font(PanelText::Title),
            theme.text,
            Align::Start,
        );
        let usable = !self.stale && cx.world.handled_elsewhere(Service::Notifications).is_none();
        for (id, r, label) in buttons {
            if id == DND {
                // A toggle: `card_active` while on (03 §6.6.3).
                frame.fill(
                    (DND_ON, 0),
                    r,
                    if self.dnd {
                        theme.card_active
                    } else {
                        Rgba::rgba(0, 0, 0, 0)
                    },
                    [4.0; 4],
                );
            }
            button(&mut frame, &ctx, id, r, label, ButtonKind::Secondary, usable);
        }

        // The list.
        let top = POPUP_PAD + HEADER + HEADER_GAP;
        let viewport = rect(
            POPUP_PAD,
            top,
            Self::card_width(size.w),
            (size.h - top - POPUP_PAD).max(0),
        );
        if self.cards.is_empty() {
            let line = cx
                .world
                .handled_elsewhere(Service::Notifications)
                .unwrap_or(strings::NO_NOTIFICATIONS);
            frame.text(
                (LIST, 1),
                rect(viewport.loc.x, viewport.loc.y, viewport.size.w, EMPTY),
                line,
                theme.font(PanelText::Body),
                theme.subtext,
                Align::Centre,
            );
            return frame;
        }
        let width = viewport.size.w;
        let heights: Vec<i32> = self
            .cards
            .iter()
            .map(|card| self.height(card, width, cx, lcx))
            .collect();
        let content = heights.iter().sum::<i32>() + CARD_GAP * (heights.len() as i32 - 1);
        let draw = CardDraw {
            kind: CardKind::History,
            now_unix_ms: cx.now.unix_ms,
            stale: self.stale,
            theme,
        };
        let (viewport_top, viewport_bottom) = (viewport.loc.y, viewport.loc.y + viewport.size.h);
        scroll_view(&mut frame, &ctx, LIST, viewport, content, |frame, y0| {
            let mut y = y0;
            for (card, h) in self.cards.iter().zip(&heights) {
                // Only the cards that show are laid out and drawn.
                if y + h > viewport_top && y < viewport_bottom {
                    let laid = CardLayout::new(card, width, HISTORY_BODY_LINES, lcx.measure, theme, lcx.theme);
                    draw_card(frame, &ctx, card, &laid, (viewport.loc.x, y).into(), &draw);
                    frame.stop(card.card_widget(), rect(viewport.loc.x, y, width, *h));
                }
                y += h + CARD_GAP;
            }
        });
        frame
    }

    fn activate(&mut self, cx: &Cx<'_>, widget: WidgetId, how: PanelActivation) -> Vec<Intent> {
        let left = matches!(
            how,
            PanelActivation::Click {
                button: MouseButton::Left,
                ..
            } | PanelActivation::Key(Activation::Enter | Activation::Space)
        );
        let usable = !self.stale && cx.world.handled_elsewhere(Service::Notifications).is_none();
        if widget == DND && left && usable {
            self.dnd = !self.dnd;
            return vec![Intent::Helper {
                body: Req::SetDnd { on: self.dnd },
                target: ReplyTarget::None,
            }];
        }
        if widget == CLEAR && left && usable {
            return vec![Intent::Helper {
                body: Req::NotifClearAll,
                target: ReplyTarget::None,
            }];
        }
        let Some((card, part)) = self.part(widget) else {
            return Vec::new();
        };
        match click(card, &part, how, self.stale) {
            // Then the popup closes; the helper removes the entry unless it is resident (Q).
            Some(CardClick::Invoke(key)) => vec![Intent::NotifInvoke { id: card.id, key }, Intent::ClosePopup],
            Some(CardClick::Open(url)) => vec![Intent::OpenUrl(url)],
            Some(CardClick::Dismiss) => vec![Intent::Helper {
                body: Req::NotifDismiss { ids: vec![card.id] },
                target: ReplyTarget::None,
            }],
            None => Vec::new(),
        }
    }

    fn wall_changed(&mut self, world: &World) -> bool {
        // Laid out again only when an age label reads something else (03 §6.6.3).
        let ages: Vec<String> = self.cards.iter().map(|card| card.age(world.wall.unix_ms)).collect();
        let changed = ages != self.ages;
        self.ages = ages;
        changed
    }

    fn wall_wants(&self, cx: &Cx<'_>) -> WallWants {
        self.cards
            .iter()
            .map(|card| card.wall_wants(cx.now.unix_ms))
            .fold(WallWants::default(), WallWants::merge)
    }

    fn model_changed(&mut self, model: &PanelModel, world: &World) -> bool {
        if !affects_cards(world) {
            return false;
        }
        let cards = history(model, &world.desk);
        let dnd = dnd_of(model);
        let stale = model.domain(Domain::Notifications).stale;
        let changed = cards != self.cards || dnd != self.dnd || stale != self.stale;
        // Heights of cards that are gone, or changed, are measured again.
        self.heights
            .borrow_mut()
            .retain(|id, _| cards.iter().any(|card| card.id == *id) && self.cards.iter().any(|old| old.id == *id));
        for card in &cards {
            if self.cards.iter().find(|old| old.id == card.id) != Some(card) {
                self.heights.borrow_mut().remove(&card.id);
            }
        }
        self.ages = cards.iter().map(|card| card.age(world.wall.unix_ms)).collect();
        self.cards = cards;
        self.dnd = dnd;
        self.stale = stale;
        changed
    }

    fn veil(&self, cx: &Cx<'_>) -> Veil {
        history_veil(&self.cards, cx.desk)
    }

    fn anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec> {
        let mut anchors = vec![AnchorSpec::surface("notifications")];
        anchors.push(
            AnchorSpec::widget("notifications:dnd", DND)
                .label(strings::DO_NOT_DISTURB)
                .state(AnchorState {
                    selected: self.dnd,
                    ..AnchorState::default()
                }),
        );
        if !self.cards.is_empty() {
            anchors.push(AnchorSpec::widget("notifications:clear", CLEAR).label(strings::CLEAR));
        }
        for card in &self.cards {
            anchors.extend(card.anchors("notification", false, cx.now.unix_ms, self.stale));
        }
        anchors
    }
}

/// How long a toast of `notification` shows ([`rules::toast_duration`]).
pub fn toast_duration(notification: &Notification, world: &World) -> Option<Duration> {
    rules::toast_duration(notification, &world.config.notifications)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use skarn_panel_proto::panel::{AppId, Event, Object, Prefs, RichText as ProtoText, Span};

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{
            config::PanelConfig,
            core::model::Staged,
            fixtures,
            testkit::{PanelHarness, OUT},
        },
        ui::kit::{measure::MeasureCache, time::Resolution},
    };

    /// A notification `id` from `app`, received at `received_unix_ms`.
    fn note(id: u32, app: &str, summary: &str, received_unix_ms: i64) -> Notification {
        Notification {
            id: NotifId(id),
            app_name: app.into(),
            app_icon: IconRef::None,
            desktop_entry: None,
            sender_pids: Vec::new(),
            summary: summary.into(),
            body: ProtoText {
                spans: vec![Span {
                    text: "body".into(),
                    ..Span::default()
                }],
                links: Vec::new(),
            },
            actions: Vec::new(),
            default_action: false,
            action_icons: false,
            image: None,
            urgency: Urgency::Normal,
            category: None,
            resident: false,
            transient: false,
            expire_timeout_ms: -1,
            received_unix_ms,
            alive: true,
        }
    }

    /// A model holding `notifications` (and the fixture's apps).
    fn model_with(notifications: &[Notification], dnd: bool) -> PanelModel {
        let mut model = fixtures::model();
        let mut stage = |op| model.stage(op).expect("within the bounds");
        stage(Staged::Snapshot(Domain::Notifications));
        for notification in notifications {
            stage(Staged::Upsert(Object::Notification(notification.clone())));
        }
        stage(Staged::Upsert(Object::Prefs(Prefs { dnd, wallpaper: None, launcher_size: None, pinned: Vec::new() })));
        model.apply_done().expect("the batch applies");
        model
    }

    fn world() -> World {
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        world.desk = fixtures::desk();
        world.wall = fixtures::wall(Duration::ZERO);
        world
    }

    fn name_of(icon: &CardIcon) -> Option<&str> {
        match icon {
            CardIcon::Theme(source) => source.name.as_deref().or(Some(source.app_id.as_str())),
            CardIcon::Image(_) => None,
        }
    }

    #[test]
    fn the_icon_is_the_senders_window_then_its_entry_then_its_name() {
        let model = fixtures::model();
        let desk = fixtures::desk();
        // The sender's parent owns Konsole's window (pid 1002): its icon, whatever else it says.
        let mut n = note(1, "Firefox", "x", 0);
        n.sender_pids = vec![77, 1002];
        n.desktop_entry = Some(AppId("firefox".into()));
        assert_eq!(name_of(&card_icon(&n, &model, &desk)), Some("org.kde.konsole"));
        // No window: the desktop entry's icon.
        n.sender_pids = vec![77];
        assert_eq!(name_of(&card_icon(&n, &model, &desk)), Some("firefox"));
        // No entry: an app named as the sender says, in any case.
        n.desktop_entry = None;
        n.app_name = "visual studio code".into();
        assert_eq!(name_of(&card_icon(&n, &model, &desk)), Some("code"));
        // Its own icon, else dialog-information.
        n.app_name = "unknown".into();
        n.app_icon = IconRef::Name("mail-unread".into());
        assert_eq!(name_of(&card_icon(&n, &model, &desk)), Some("mail-unread"));
        n.app_icon = IconRef::Image(skarn_panel_proto::panel::ImageId([3; 16]));
        assert!(matches!(card_icon(&n, &model, &desk), CardIcon::Image(_)));
        n.app_icon = IconRef::None;
        assert_eq!(name_of(&card_icon(&n, &model, &desk)), Some("dialog-information"));
    }

    /// A notification is veiled in captures by a window marked "no screen cast" that sent it:
    /// by the sender's process (or a parent of it), by its desktop entry, or by the name it
    /// gave, against the windows as they are when the capture asks.
    #[test]
    fn a_notification_is_veiled_by_the_marked_window_that_sent_it() {
        let model = fixtures::model();
        let mut desk = fixtures::desk();
        let card = |pids: &[u32], entry: Option<&str>, name: &str, desk: &DeskView| {
            let mut n = note(1, name, "s", 1000);
            n.sender_pids = pids.to_vec();
            n.desktop_entry = entry.map(|entry| AppId(entry.into()));
            Card::new(&n, &model, desk)
        };
        // The fixture's first window, a known process and application.
        desk.windows[0].pid = Some(4242);
        desk.windows[0].app_id = "org.example.Mail".into();
        let by_pid = card(&[4242], None, "", &desk);
        let by_parent = card(&[9000, 4242, 1], None, "", &desk);
        let by_entry = card(&[77], Some("org.example.mail"), "", &desk);
        let by_name = card(&[77], None, "ORG.EXAMPLE.MAIL", &desk);
        let other = card(&[77], Some("org.example.Other"), "Other", &desk);
        let nameless = card(&[], None, "  ", &desk);
        let all = [&by_pid, &by_parent, &by_entry, &by_name, &other, &nameless];

        // Nothing is marked: nothing is veiled.
        assert!(all.iter().all(|card| !card.veiled(&desk)));
        // Another window is: still nothing of this application.
        desk.windows[1].no_screencast = true;
        assert!(all.iter().all(|card| !card.veiled(&desk)), "{:?}", desk.windows[1].app_id);
        desk.windows[1].no_screencast = false;

        // The mail window is marked after the notifications came: they are veiled from then on.
        desk.windows[0].no_screencast = true;
        for (card, veiled) in all.iter().zip([true, true, true, true, false, false]) {
            assert_eq!(card.veiled(&desk), veiled, "{:?}", card.sender);
        }
        // A window without an application id is not "the application of a nameless sender".
        desk.windows[0].app_id = String::new();
        desk.windows[0].pid = None;
        assert!(!nameless.veiled(&desk) && !by_entry.veiled(&desk));
        desk.windows[0].app_id = "org.example.Mail".into();
        desk.windows[0].pid = Some(4242);

        // The history veils exactly those cards, by their widgets; lifted, none.
        let cards: Vec<Arc<Card>> = [&by_pid, &other, &by_entry]
            .into_iter()
            .enumerate()
            .map(|(n, card)| {
                Arc::new(Card {
                    id: NotifId(n as u32 + 1),
                    ..(*card).clone()
                })
            })
            .collect();
        assert_eq!(
            history_veil(&cards, &desk),
            Veil::Widgets(vec![cards[0].card_widget(), cards[2].card_widget()])
        );
        desk.windows[0].no_screencast = false;
        assert_eq!(history_veil(&cards, &desk), Veil::None);
    }

    #[test]
    fn the_history_is_newest_first_without_transients() {
        let mut transient = note(3, "a", "passing", 3000);
        transient.transient = true;
        let model = model_with(
            &[note(1, "a", "old", 1000), note(2, "a", "new", 2000), transient],
            false,
        );
        let ids: Vec<u32> = history(&model, &fixtures::desk())
            .iter()
            .map(|card| card.id.0)
            .collect();
        assert_eq!(ids, [2, 1]);
    }

    #[test]
    fn the_bell_counts_the_history_and_flags_an_unread_critical() {
        let world = world();
        let mut bell = Notifications::default();
        let mut critical = note(2, "Power", "Battery low", fixtures::UNIX_MS);
        critical.urgency = Urgency::Critical;
        let model = model_with(&[note(1, "a", "x", fixtures::UNIX_MS), critical], false);
        assert!(bell.model_changed(&model, &world));
        let cx = world.cx(fixtures::OUTPUT, None);
        let anchor = &bell.bar_anchors(&cx)[0];
        assert_eq!(
            (anchor.key.as_str(), anchor.label.as_deref()),
            ("notifications", Some("2"))
        );
        assert!(bell.critical_unread());
        assert_eq!(bell.tooltip(&cx, BELL).as_deref(), Some("2 notifications"));
        // Opening the history reads them.
        assert!(bell.popup(&PopupId::Notifications, &cx).is_some());
        assert!(!bell.critical_unread());
        // A change of another domain is not the bell's.
        let mut other = world;
        other.changed = DomainSet::STATS;
        assert!(!bell.model_changed(&model_with(&[], true), &other));
        assert_eq!(bell.count(), 2);

        // Do Not Disturb: the struck-out bell, its tooltip, the anchor selected.
        let dnd = World {
            changed: DomainSet::PREFS,
            ..other
        };
        assert!(bell.model_changed(&model_with(&[], true), &dnd));
        let cx = dnd.cx(fixtures::OUTPUT, None);
        assert!(bell.bar_anchors(&cx)[0].state.selected);
        assert_eq!(bell.tooltip(&cx, BELL).as_deref(), Some("Do not disturb"));
        assert_eq!(bell.bar_anchors(&cx)[0].label.as_deref(), Some("0"));
    }

    #[test]
    fn the_bell_keeps_its_width_while_the_count_keeps_its_digits() {
        let world = world();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        let cx = world.cx(fixtures::OUTPUT, None);
        let width = |count: u32, measure: &mut TextMeasure<'_>| {
            let notes: Vec<Notification> = (1..=count).map(|n| note(n, "a", "x", 0)).collect();
            let mut bell = Notifications::default();
            bell.model_changed(&model_with(&notes, false), &world);
            bell.bar_item(&cx, measure)
        };
        let fixed = |item: Option<BarItem>| match item {
            Some(BarItem::Fixed(width)) => width,
            other => panic!("{other:?}"),
        };
        let (none, two, seven, twelve) = (
            fixed(width(0, &mut measure)),
            fixed(width(2, &mut measure)),
            fixed(width(7, &mut measure)),
            fixed(width(12, &mut measure)),
        );
        assert_eq!(two, seven);
        assert!(none < two && two < twelve, "{none:?} {two:?} {twelve:?}");
        // Switched off in the config: no bell.
        let off = World {
            config: PanelConfig {
                notifications: crate::panel::config::NotificationsConfig {
                    enable: false,
                    ..Default::default()
                },
                ..PanelConfig::default()
            },
            ..world
        };
        let bell = Notifications::default();
        assert_eq!(bell.bar_item(&off.cx(fixtures::OUTPUT, None), &mut measure), None);
    }

    #[test]
    fn the_history_asks_for_the_next_age_change() {
        // Received at 14:05:30, looked at at the minute tick of 14:07:00: `1m` until 14:07:30.
        let received = fixtures::UNIX_MS + 20_000;
        let mut world = world();
        world.wall.unix_ms = received + 90_000;
        let mut bell = Notifications::default();
        bell.model_changed(&model_with(&[note(1, "a", "x", received)], false), &world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let popup = bell.popup(&PopupId::Notifications, &cx).expect("the history");
        assert_eq!(
            popup.wall_wants(&cx),
            WallWants {
                seconds: false,
                at_unix_ms: Some(received + 120_000)
            }
        );
        // A second-old one wants seconds.
        let fresh = note(2, "a", "y", world.wall.unix_ms - 1000);
        bell.model_changed(&model_with(&[note(1, "a", "x", received), fresh], false), &world);
        let popup = bell.popup(&PopupId::Notifications, &cx).expect("the history");
        let wants = popup.wall_wants(&cx);
        assert!(wants.seconds);
        assert_eq!(wants.at_unix_ms, Some(world.wall.unix_ms + 1000));
    }

    #[test]
    fn a_click_on_a_card_does_what_the_card_says() {
        let world = world();
        let mut mail = note(1, "Mail", "Anna", fixtures::UNIX_MS);
        mail.default_action = true;
        let mut call = note(2, "Phone", "Call", fixtures::UNIX_MS);
        call.actions = vec![NotifAction {
            key: "accept".into(),
            label: "Accept".into(),
        }];
        call.body = ProtoText {
            spans: vec![
                Span {
                    text: "web".into(),
                    link: Some(0),
                    ..Span::default()
                },
                Span {
                    text: "file".into(),
                    link: Some(1),
                    ..Span::default()
                },
            ],
            links: vec!["https://example.org".into(), "file:///etc/passwd".into()],
        };
        let mut bell = Notifications::default();
        bell.model_changed(&model_with(&[mail, call], false), &world);
        let cx = world.cx(fixtures::OUTPUT, None);
        let mut popup = bell.popup(&PopupId::Notifications, &cx).expect("the history");
        let left = PanelActivation::Click {
            button: MouseButton::Left,
            double: false,
        };
        let middle = PanelActivation::Click {
            button: MouseButton::Middle,
            double: false,
        };
        let card = |id: u32| widget_id(&format!("notification/{id}/card"));
        // The default action, then the popup closes.
        assert_eq!(
            popup.activate(&cx, card(1), left),
            [
                Intent::NotifInvoke {
                    id: NotifId(1),
                    key: "default".into()
                },
                Intent::ClosePopup
            ]
        );
        // A card without a default action does nothing; its button invokes.
        assert!(popup.activate(&cx, card(2), left).is_empty());
        assert_eq!(
            popup.activate(&cx, widget_id("notification/2/action/accept"), left),
            [
                Intent::NotifInvoke {
                    id: NotifId(2),
                    key: "accept".into()
                },
                Intent::ClosePopup
            ]
        );
        // Links open only for http, https and mailto.
        assert_eq!(
            popup.activate(&cx, widget_id("notification/2/link/0"), left),
            [Intent::OpenUrl("https://example.org".into())]
        );
        assert!(popup.activate(&cx, widget_id("notification/2/link/1"), left).is_empty());
        // The close button or a middle click dismisses.
        let dismiss = |id: u32| {
            vec![Intent::Helper {
                body: Req::NotifDismiss { ids: vec![NotifId(id)] },
                target: ReplyTarget::None,
            }]
        };
        assert_eq!(popup.activate(&cx, widget_id("notification/1/close"), left), dismiss(1));
        assert_eq!(popup.activate(&cx, card(2), middle), dismiss(2));
        // The header's buttons.
        assert_eq!(
            popup.activate(&cx, DND, left),
            [Intent::Helper {
                body: Req::SetDnd { on: true },
                target: ReplyTarget::None,
            }]
        );
        assert_eq!(
            popup.activate(&cx, CLEAR, left),
            [Intent::Helper {
                body: Req::NotifClearAll,
                target: ReplyTarget::None,
            }]
        );
    }

    #[test]
    fn a_card_lays_out_its_parts_in_its_width() {
        let world = world();
        let model = fixtures::model();
        let kit = world.theme.kit();
        let mut cache = MeasureCache::new();
        let mut measure = TextMeasure::estimating(&mut cache);
        for notification in fixtures::notifications() {
            let card = Card::new(&notification, &model, &world.desk);
            let laid = CardLayout::new(&card, 376, HISTORY_BODY_LINES, &mut measure, &world.theme, &kit);
            let bounds = Rect::from_size(laid.size);
            let mut parts = vec![laid.icon, laid.app, laid.age, laid.close, laid.summary];
            parts.extend(laid.image);
            parts.extend(laid.actions.iter().copied());
            assert!(
                parts.iter().all(|part| bounds.contains_rect(*part)),
                "{card:?}: {laid:?}"
            );
            assert_eq!(laid.image.is_some(), card.image.is_some());
            assert_eq!(laid.actions.len(), card.actions.len());
            // The age never moves the app name: its room is the widest label's.
            assert!(laid.app.loc.x + laid.app.size.w < laid.age.loc.x);
        }
    }

    /*
     * On the whole compositor
     */

    /// Sends `notifications` as the helper's history, then announces `arrived` (in that order,
    /// one batch), and turns until the UI heard it.
    fn send(h: &mut PanelHarness, notifications: &[Notification], arrived: &[u32]) {
        h.helper.snapshot(
            Domain::Notifications,
            notifications.iter().cloned().map(Object::Notification),
        );
        for id in arrived {
            h.helper.event(Event::NotificationArrived {
                id: NotifId(*id),
                replaced: false,
            });
        }
        let seq = h.helper.done();
        let want = notifications.len();
        h.turn_until("the notifications", move |state| {
            state.panel.core.model.notifications().count() == want
        });
        let _ = seq;
        h.turn();
    }

    fn toasts(h: &PanelHarness) -> Vec<u32> {
        h.state.panel.ui.toasts.iter().map(|toast| toast.card.id.0).collect()
    }

    #[test]
    fn a_notification_toasts_above_the_bar_and_a_click_invokes_it() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("a toast");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        let mut mail = note(7, "Mail", "Hello", fixtures::UNIX_MS);
        mail.default_action = true;
        send(&mut h, &[mail], &[7]);
        assert_eq!(toasts(&h), [7]);
        let (output, toast) = h.anchor("toast:7");
        assert_eq!(output, OUT);
        // 10 px from the right edge, 5 px above the 46 px bar and the 8 px gap under it (03 §6.6.4).
        assert_eq!(toast.rect.loc.x + toast.rect.size.w, 1280 - 10);
        assert_eq!(toast.rect.loc.y + toast.rect.size.h, 720 - 8 - 46 - 5);
        assert_eq!(toast.rect.size.w, 380);
        assert_eq!(h.anchor("toast:7:age").1.label.as_deref(), Some("0s"));
        // The bell counts it.
        assert_eq!(h.anchor("notifications").1.label.as_deref(), Some("1"));

        // The pointer on it stops its time; leaving starts it again.
        let point = h.anchor_point("toast:7");
        h.move_to(point);
        let running = |h: &PanelHarness| h.state.panel.ui.toasts.iter().all(|toast| toast.timer.running());
        assert!(!running(&h), "paused while hovered");
        let launcher = h.anchor_point("launcher");
        h.move_to(launcher);
        assert!(running(&h));

        // A click invokes the default action with a token, and the toast goes.
        h.click("toast:7");
        let (_, request) = h.helper_request();
        match request {
            Req::NotifInvoke { id, key, token } => {
                assert_eq!((id, key.as_str()), (NotifId(7), "default"));
                assert!(!token.is_empty(), "a token for the click");
            }
            other => panic!("{other:?}"),
        }
        assert!(toasts(&h).is_empty());
        assert!(!h.anchors().iter().any(|(_, anchor)| anchor.key.starts_with("toast:")));
        // It stays in the history until the helper says otherwise.
        assert_eq!(h.anchor("notifications").1.label.as_deref(), Some("1"));
    }

    #[test]
    fn the_close_button_hides_a_toast_and_the_sender_closing_it_too() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("toasts hidden");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        let (one, two) = (
            note(1, "a", "One", fixtures::UNIX_MS),
            note(2, "a", "Two", fixtures::UNIX_MS),
        );
        send(&mut h, &[one.clone(), two.clone()], &[1, 2]);
        assert_eq!(toasts(&h), [1, 2]);
        // The newer nearest the bar, the older above it, 8 px apart.
        let (older, newer) = (h.anchor("toast:1").1.rect, h.anchor("toast:2").1.rect);
        assert_eq!(older.loc.y + older.size.h + 8, newer.loc.y);
        h.click("toast:2:close");
        assert_eq!(toasts(&h), [1]);
        // The older one moves down to the bar.
        assert_eq!(h.anchor("toast:1").1.rect.loc.y + older.size.h, 720 - 8 - 46 - 5);
        // Nothing went to the helper: it is still in the history.
        assert_eq!(h.anchor("notifications").1.label.as_deref(), Some("2"));
        // The helper removes the other (its sender closed it): its toast goes.
        h.helper
            .remove(skarn_panel_proto::panel::ObjectRef::Notification(NotifId(1)));
        h.helper.done();
        h.turn_until("the removal", |state| {
            state.panel.core.model.notifications().count() == 1
        });
        h.turn();
        assert!(toasts(&h).is_empty());
    }

    #[test]
    fn ages_turn_at_their_own_instant_not_at_the_minute() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("ages");
        // Received at 14:05:30; the history opened at the minute tick of 14:07:00.
        let received = fixtures::UNIX_MS + 20_000;
        h.set_wall_clock(received + 90_000, 0);
        send(&mut h, &[note(9, "a", "x", received)], &[]);
        assert!(toasts(&h).is_empty(), "no event: no toast (a snapshot's replay)");
        h.click("notifications");
        assert_eq!(h.anchor("notification:9:age").1.label.as_deref(), Some("1m"));
        // The clock is asked for 14:07:30, not 14:08:00, and ticks at minutes.
        let now = h.state.panel.clock.now(h.now());
        let (host, source) = h.state.panel.host_and_source();
        assert_eq!(host.wall_wants(source, &now).at_unix_ms, Some(received + 120_000));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);
        h.advance(Duration::from_secs(29));
        assert_eq!(h.anchor("notification:9:age").1.label.as_deref(), Some("1m"));
        h.advance(Duration::from_secs(1));
        assert_eq!(h.anchor("notification:9:age").1.label.as_deref(), Some("2m"));
    }

    #[test]
    fn do_not_disturb_from_the_bell_lets_only_critical_ones_toast() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("do not disturb");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        let bell = h.anchor_point("notifications");
        h.click_at(bell, crate::panel::host::MouseButton::Right);
        let (_, request) = h.helper_request();
        assert_eq!(request, Req::SetDnd { on: true });
        assert!(h.anchor("notifications").1.state.selected, "shown at once");
        // The helper confirms it, then a normal and a critical notification arrive.
        h.helper.snapshot(
            Domain::Prefs,
            [Object::Prefs(Prefs {
                dnd: true,
                wallpaper: None,
                launcher_size: None,
                pinned: Vec::new(),
            })],
        );
        let mut critical = note(2, "Power", "Battery low", fixtures::UNIX_MS);
        critical.urgency = Urgency::Critical;
        send(&mut h, &[note(1, "a", "x", fixtures::UNIX_MS), critical], &[1, 2]);
        assert_eq!(toasts(&h), [2]);
        // A critical toast has no time line and no timeout.
        assert!(h
            .state
            .panel
            .ui
            .toasts
            .iter()
            .all(|toast| toast.timer.expiry().is_none()));
        assert!(h.anchor("notifications").1.state.selected);
    }

    #[test]
    fn the_open_history_takes_the_toasts_and_a_gone_notification_never_toasts() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("suppressed toasts");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        send(&mut h, &[note(1, "a", "x", fixtures::UNIX_MS)], &[1]);
        assert_eq!(toasts(&h), [1]);
        // The history opens: the toast hides at once; what arrives now shows there only.
        h.click("notifications");
        assert!(toasts(&h).is_empty());
        let (_, popup) = h.anchor("notifications:clear");
        assert_eq!(popup.label.as_deref(), Some("Clear"));
        send(
            &mut h,
            &[
                note(1, "a", "x", fixtures::UNIX_MS),
                note(2, "a", "y", fixtures::UNIX_MS),
            ],
            &[2],
        );
        assert!(toasts(&h).is_empty());
        assert_eq!(h.anchor("notification:2").1.label.as_deref(), Some("y"));
        h.key("Escape");
        assert!(toasts(&h).is_empty(), "closing the history brings no toast back");
        // An announcement of a notification the model no longer holds (dismissed in the same
        // batch, HLP.3) is ignored.
        send(&mut h, &[note(1, "a", "x", fixtures::UNIX_MS)], &[2]);
        assert!(toasts(&h).is_empty());
        assert!(h
            .state
            .panel
            .ui
            .applied
            .iter()
            .all(|intent| !matches!(intent, Intent::NotifInvoke { .. })));
    }
}
