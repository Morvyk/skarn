//! The polkit dialog (03 §6.12, contract L39, L42): what Skarn shows when polkit asks its agent,
//! skarn-auth, to authenticate someone, and the conversation with PAM's polkit helper that the
//! dialog holds through skarn-auth.
//!
//! # A modal dialog, not a panel surface
//!
//! The dialog is one of S1's system-modal dialogs ([`Dialog`], shown by the modal manager
//! [`crate::ui::Ui`]), not a surface of the panel's host. That is what 03 §6.12 asks for, and it
//! is the one place that gives all of it: the keyboard is the dialog's alone and no client holds
//! it while the dialog is up, it is drawn over fullscreen windows, physical input only reaches it
//! (a synthetic key is dropped before the manager), a scrim dims every output, no capture holds
//! it, and the seat's focus is given back when it closes. The panel's host would offer none of
//! that (its popups are captured, and a fullscreen window hides them), and its key queue keeps a
//! copy of every key typed into a field.
//!
//! The password field is a [`SecretEdit`]: the manager hands the dialog each key by reference
//! ([`Dialog::key`]), the dialog turns it into an edit at once and keeps nothing of the key, and
//! the manager's own repeat follows navigation keys only (a [`NavKey`](crate::ui::kit::nav::NavKey),
//! never what a key typed). The field's one locked page moves into the
//! [`Secret`](skarn_panel_proto::Secret) sent to skarn-auth ([`Skarn::panel_polkit_respond`]); it
//! is zeroed on submit, at Ctrl+U, after [`IDLE_CLEAR`] without a key and when the dialog goes.
//! When PAM asks for an answer that may be shown as typed (`echo`), the field is a plain text
//! field instead (a user name, a one-time code): that is not a secret, and it is the only case
//! in which typed text is drawn.
//!
//! # The conversation (01 §6.5, §8.3)
//!
//! [`PolkitEvent::Show`] opens the dialog and starts the conversation as the request's first
//! identity ([`Skarn::panel_polkit_start`]). PAM's prompt becomes the field's placeholder; Enter
//! or Authenticate sends the field ([`Skarn::panel_polkit_respond`]) and the field waits for the
//! result. `Authorised` (and [`PolkitEvent::Closed`], when polkit or skarn-auth ends the request)
//! closes the dialog. After `Failed` or `Error` the request is still pending in skarn-auth: the
//! dialog says so, clears the field and starts again, which brings a new prompt; skarn-auth ends
//! the request itself after its third failure. A start that answers `Error` again and again,
//! without a prompt between, is not repeated: the dialog stops and Authenticate starts it once
//! more. Esc and Cancel cancel the request ([`Skarn::panel_polkit_cancel`]). With several
//! identities a dropdown chooses whom to authenticate as, which restarts the conversation.
//!
//! The dialog lives in the modal manager, which the dialog's code cannot call back into: what it
//! wants of the panel (a password to send, another identity to start) it leaves in its
//! [`Model`]'s outbox, which [`Skarn::panel_polkit_drain`] empties at the end of every input
//! event (`ui_apply`). The same [`Model`] is what the core's events update, whether the dialog is
//! the visible one or waits behind another.
//!
//! While the session is locked skarn-auth's requests wait in the core; the manager suspends a
//! dialog that was up when the lock began and brings it back at the unlock.

use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use skarn_panel_proto::auth::{Identity, IdentityKind, PolkitOutcome, PolkitRequest};
use smithay::{
    input::{keyboard::Keysym, pointer::CursorIcon},
    utils::{Logical, Size},
};
use tracing::{debug, warn};

use super::{core::PanelEvent, core::PolkitEvent, strings};
use crate::{
    state::Skarn,
    ui::{
        kit::{
            rect, row_end, text,
            text_edit::{FieldKey, TextEdit},
            widget_id,
            widgets::{
                button, card,
                dropdown::{dropdown, DROPDOWN_HEIGHT},
                entry::{SecretEdit, SecretKey},
                ButtonKind, Ctx, BUTTON_HEIGHT,
            },
            Align, Column, Frame, RichText, TextStyle, Theme, WidgetId, WidgetState,
        },
        Activation, Cancel, Dialog, Modal, ModalOwner, Outcome, Reaction, UiKey,
    },
};

/// How long the field keeps what was typed without a key: then it is zeroed ([AP] §4.6).
pub const IDLE_CLEAR: Duration = Duration::from_secs(30);

/// The most a typed answer may be: the auth link's limit for a secret (01 §6.5).
const MAX_ANSWER: usize = 1024;

/// A conversation that answers `Error` this many times without a prompt in between is not
/// started again by itself.
const MAX_RESTARTS: u8 = 2;

// ---- what the dialog is made of --------------------------------------------------------------

/// The card's width, and the least it gets on a narrow output (03 §6.12).
const CARD_W: i32 = 440;
const NARROW_CARD: i32 = 300;
/// The card keeps this far from the edges of its output.
const SCREEN_MARGIN: i32 = 20;
/// The margin inside the card, and the space between its parts (03 §6.12).
const PAD: i32 = 20;
const GAP: i32 = 14;
/// The request's icon.
const ICON: i32 = 48;
/// The room between the heading and the message.
const HEAD_GAP: i32 = 4;
/// The most lines of the message that show; a longer one is cut with an ellipsis.
const MAX_MESSAGE_LINES: i32 = 4;
/// The password field's height.
const FIELD_H: i32 = 38;
const FIELD_PAD: i32 = 12;
/// A choice of identity, and the space between two.
const CHOICE_H: i32 = 32;
const CHOICE_GAP: i32 = 4;
/// The Details expander's button.
const DETAILS_W: i32 = 110;
const DETAILS_H: i32 = 30;
/// The details' rows: the key's share of the width, and the space between them.
const DETAIL_KEY_SHARE: i32 = 36;
const DETAIL_GAP: i32 = 2;
/// The footer's buttons.
const BUTTON_W: i32 = 116;
const BUTTON_GAP: i32 = 8;
/// The icon the dialog shows for a request that names none (03 §6.12).
const DEFAULT_ICON: &str = "dialog-password";

pub const IDENTITY: WidgetId = widget_id("polkit/identity");
pub const FIELD: WidgetId = widget_id("polkit/field");
pub const DETAILS: WidgetId = widget_id("polkit/details");
pub const CANCEL: WidgetId = widget_id("polkit/cancel");
pub const CONFIRM: WidgetId = widget_id("polkit/confirm");
const ICON_ID: WidgetId = widget_id("polkit/icon");
const TITLE: WidgetId = widget_id("polkit/title");
const MESSAGE: WidgetId = widget_id("polkit/message");
const LINE: WidgetId = widget_id("polkit/line");
const WHO: WidgetId = widget_id("polkit/who");
const DETAIL: WidgetId = widget_id("polkit/detail");

/// The widget of the choice of identity number `index`.
pub fn choice_id(index: usize) -> WidgetId {
    widget_id(&format!("polkit/choice/{index}"))
}

// ---- the model -------------------------------------------------------------------------------

/// Where the conversation with skarn-auth stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conversation {
    /// A start was sent: nothing to answer until PAM asks.
    Starting,
    /// PAM asked: the field takes the answer.
    Prompt,
    /// The answer went to PAM: the field waits for the result.
    Checking,
    /// Starts that came to nothing: Authenticate starts again.
    Stopped,
}

/// The line under the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub error: bool,
}

/// What the dialog asks of the panel: left in [`Model::outbox`] for
/// [`Skarn::panel_polkit_drain`].
#[derive(Debug)]
pub enum Effect {
    /// The answer to PAM's prompt.
    Respond(skarn_panel_proto::Secret),
    /// (Re)start the conversation as identity number `n`.
    Start(u32),
}

/// One request's dialog state, shared between the dialog (which the modal manager owns) and the
/// panel (which feeds it the core's events); see the module documentation.
#[derive(Debug)]
pub struct Model {
    request: PolkitRequest,
    /// The message, as the paragraph the card draws (the same one at every layout).
    message: Arc<RichText>,
    /// The identity the conversation runs as (an index into the request's).
    identity: usize,
    conversation: Conversation,
    /// PAM's prompt, without its trailing colon ("Password" when it said none).
    placeholder: String,
    /// The prompt may be answered in the open.
    echo: bool,
    /// A password: dots, never text.
    secret: SecretEdit,
    /// An answer PAM allows shown as typed.
    text: TextEdit,
    line: Option<Line>,
    /// The Details expander is open; the list of identities is.
    details: bool,
    choosing: bool,
    /// Starts sent since PAM last asked for something.
    restarts: u8,
    /// When the last key went in, on the manager's clock (for [`IDLE_CLEAR`]).
    typed: Option<Duration>,
    outbox: Vec<Effect>,
}

impl Model {
    /// The dialog of `request`, its conversation starting.
    pub fn new(request: PolkitRequest) -> Model {
        let message = Arc::new(RichText::plain(Self::message_of(&request)));
        Model {
            request,
            message,
            identity: 0,
            conversation: Conversation::Starting,
            placeholder: String::new(),
            echo: false,
            secret: SecretEdit::new(),
            text: TextEdit::new(String::new(), MAX_ANSWER),
            line: None,
            details: false,
            choosing: false,
            restarts: 0,
            typed: None,
            outbox: Vec::new(),
        }
    }

    /// The preview's dialog (`panel-polkit`, 04 §2.5): the fixture's request with `identities`,
    /// PAM waiting for a password after one wrong try, and with `open` the list of identities
    /// and the details open.
    pub(crate) fn fixture(identities: usize, open: bool) -> Model {
        let mut model = Model::new(super::fixtures::polkit_request(identities));
        model.prompt(false, "Password: ");
        model.line = Some(Line {
            text: strings::POLKIT_FAILED.to_owned(),
            error: true,
        });
        model.choosing = open && identities > 1;
        model.details = open;
        model
    }

    /// The message the card shows for `request`: its own, else the stock line.
    fn message_of(request: &PolkitRequest) -> &str {
        if request.message.trim().is_empty() {
            strings::POLKIT_NO_MESSAGE
        } else {
            request.message.trim()
        }
    }

    pub fn req(&self) -> u64 {
        self.request.req
    }

    /// The message as drawn (for the test socket's `dialog`).
    pub fn message_text(&self) -> &str {
        Self::message_of(&self.request)
    }

    pub fn conversation(&self) -> Conversation {
        self.conversation
    }

    /// How many chars the field holds.
    pub fn typed_chars(&self) -> usize {
        if self.echo {
            self.text.text().chars().count()
        } else {
            self.secret.chars()
        }
    }

    pub fn line(&self) -> Option<&Line> {
        self.line.as_ref()
    }

    /// The identity the conversation runs as, as an index into the request's.
    pub fn identity(&self) -> usize {
        self.identity
    }

    /// The icon of the request: its own, else a padlock.
    fn icon_name(&self) -> &str {
        let name = self.request.icon_name.trim();
        if name.is_empty() {
            DEFAULT_ICON
        } else {
            name
        }
    }

    /// Zeroes whatever the field holds.
    fn clear_field(&mut self) {
        self.secret.clear();
        self.text.clear();
        self.typed = None;
    }

    /// PAM asks for an answer: the field takes it, empty.
    fn prompt(&mut self, echo: bool, text: &str) {
        self.echo = echo;
        self.placeholder = super::lock_screen::placeholder(text);
        self.conversation = Conversation::Prompt;
        self.restarts = 0;
        self.clear_field();
    }

    /// PAM says something.
    fn info(&mut self, error: bool, text: &str) {
        self.line = Some(Line {
            text: text.trim().to_owned(),
            error,
        });
    }

    /// The conversation begins again as identity `index` (a choice, or Authenticate after it
    /// stopped): the field is empty and nothing of the last try shows.
    fn restart(&mut self, index: usize) {
        self.identity = index;
        self.conversation = Conversation::Starting;
        self.restarts = 0;
        self.line = None;
        self.choosing = false;
        self.clear_field();
        self.outbox.push(Effect::Start(index as u32));
    }

    /// Whether the field takes keys now.
    fn accepts(&self) -> bool {
        self.conversation == Conversation::Prompt
    }

    /// Sends what the field holds as the answer, and waits for the result. Nothing when PAM
    /// asked nothing yet, or the answer is still being checked.
    fn submit(&mut self) -> bool {
        if self.conversation == Conversation::Stopped {
            let identity = self.identity;
            self.restart(identity);
            return true;
        }
        if !self.accepts() {
            return false;
        }
        let taken = if self.echo {
            let answer = skarn_panel_proto::Secret::from_bytes(self.text.text().as_bytes());
            self.text.clear();
            answer
        } else {
            self.secret.take()
        };
        self.typed = None;
        self.line = None;
        match taken {
            Ok(secret) => {
                self.outbox.push(Effect::Respond(secret));
                self.conversation = Conversation::Checking;
            }
            // A newline or NUL no PAM answer holds, or a page that cannot be had: nothing is
            // sent, and the field is empty again.
            Err(err) => warn!("the answer cannot be sent: {err}"),
        }
        true
    }

    /// A key while the field has the keyboard focus. Whether it was the field's.
    fn key(&mut self, key: &UiKey, now: Duration) -> bool {
        if matches!(key.modified, Keysym::Return | Keysym::KP_Enter) && !(key.mods.alt || key.mods.logo) {
            // Enter always submits from the field; before PAM has asked it does nothing.
            self.submit();
            return true;
        }
        if !self.accepts() {
            return false;
        }
        let changed = if self.echo {
            match TextEdit::field_key(key) {
                // The field stops at what the link takes ([`MAX_ANSWER`]), as the password field does.
                Some(FieldKey::Edit(edit)) => self.text.apply(edit),
                // No clipboard reaches a field that may hold a one-time code either.
                Some(_) => false,
                None => return false,
            }
        } else {
            match SecretEdit::key(key) {
                Some(SecretKey::Submit) | None => return false,
                Some(edit) => self.secret.apply(edit),
            }
        };
        if changed {
            self.typed = Some(now);
        }
        true
    }
}

/// The lines a message needs in a column `width` wide: a guess that errs high (a wide glyph
/// per char), because the layout cannot measure and a paragraph cut short loses words.
fn message_lines(text: &str, width: i32, font_size: f32) -> i32 {
    let per_line = ((width as f32) / (font_size * 0.6)).floor().max(1.0) as usize;
    let lines: usize = text
        .split('\n')
        .map(|line| line.chars().count().div_ceil(per_line).max(1))
        .sum();
    (lines as i32).clamp(1, MAX_MESSAGE_LINES)
}

/// The name a request's identity is shown by.
fn identity_label(identity: &Identity) -> String {
    strings::polkit_as(&identity.name, identity.kind == IdentityKind::Group)
}

// ---- the dialog ------------------------------------------------------------------------------

/// The polkit dialog of one request (see the module documentation).
pub struct PolkitDialog {
    model: Rc<RefCell<Model>>,
}

impl PolkitDialog {
    pub fn new(model: Rc<RefCell<Model>>) -> PolkitDialog {
        PolkitDialog { model }
    }
}

impl Dialog for PolkitDialog {
    fn layout(&self, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
        layout(&self.model.borrow(), theme, state, host)
    }

    /// The field has the keyboard focus.
    fn shown(&mut self, state: &mut WidgetState, _now: Duration) {
        state.focused = Some(FIELD);
    }

    /// The field's keys are the dialog's before the manager's: typed text, BackSpace, Ctrl+U and
    /// Enter, while the field has the focus. Tab, the arrows and Esc stay the manager's, and Enter
    /// on a button activates the button.
    fn key(&mut self, key: &UiKey, state: &mut WidgetState, now: Duration) -> Reaction {
        if state.focused != Some(FIELD) {
            return Reaction::Ignored;
        }
        if self.model.borrow_mut().key(key, now) {
            Reaction::Changed
        } else {
            Reaction::Ignored
        }
    }

    fn activate(&mut self, id: WidgetId, _how: Activation, _now: Duration) -> Reaction {
        let mut model = self.model.borrow_mut();
        match id {
            CANCEL => Reaction::Answer(Outcome::Polkit(Cancel::Dismissed)),
            CONFIRM => match model.submit() {
                true => Reaction::Changed,
                false => Reaction::Ignored,
            },
            DETAILS => {
                model.details = !model.details;
                Reaction::Changed
            }
            IDENTITY => {
                model.choosing = !model.choosing;
                Reaction::Changed
            }
            _ => match (0..model.request.identities.len()).find(|index| choice_id(*index) == id) {
                Some(index) if index == model.identity => {
                    model.choosing = false;
                    Reaction::Changed
                }
                Some(index) => {
                    model.restart(index);
                    Reaction::Changed
                }
                None => Reaction::Ignored,
            },
        }
    }

    /// A field left alone is zeroed ([`IDLE_CLEAR`]).
    fn tick(&mut self, now: Duration) -> bool {
        let mut model = self.model.borrow_mut();
        match model.typed {
            Some(typed) if now >= typed + IDLE_CLEAR && model.accepts() => {
                debug!("the polkit dialog's field was left alone: zeroed");
                model.clear_field();
                true
            }
            _ => false,
        }
    }
}

// ---- layout ----------------------------------------------------------------------------------

/// Lays the dialog out for an output of logical size `host`: the request, who it authenticates as,
/// the field, what PAM says, the details, and the buttons.
fn layout(model: &Model, theme: &Theme, state: &WidgetState, host: Size<i32, Logical>) -> Frame {
    let ctx = Ctx { theme, state };
    let card_w = (host.w - 2 * SCREEN_MARGIN).clamp(NARROW_CARD, CARD_W).min(host.w);
    let w = card_w - 2 * PAD;
    let title_h = theme.line(TextStyle::Title);
    let body_h = theme.line(TextStyle::Body);
    let caption_h = theme.line(TextStyle::Caption);
    let identities = &model.request.identities;
    let several = identities.len() > 1;

    // The heights, top to bottom; the card is as high as they and the gaps between make it.
    let text_w = (w - ICON - GAP).max(1);
    let lines = message_lines(&model.message.to_plain(), text_w, theme.font(TextStyle::Body).size);
    let head_h = ICON.max(title_h + HEAD_GAP + lines * body_h);
    let who_h = match identities.len() {
        0 => 0,
        1 => body_h,
        _ => DROPDOWN_HEIGHT,
    };
    let choices = if several && model.choosing {
        identities.len() as i32
    } else {
        0
    };
    let choices_h = if choices > 0 {
        choices * CHOICE_H + (choices - 1) * CHOICE_GAP
    } else {
        0
    };
    let line_h = model.line.as_ref().map_or(0, |_| body_h);
    // Rows of details the output has room for: the action and what polkit adds.
    let detail_rows = if model.details {
        1 + model.request.details.len() as i32
    } else {
        0
    };
    let fixed = [head_h, who_h, choices_h, FIELD_H, line_h, DETAILS_H, BUTTON_HEIGHT];
    let parts = fixed.iter().filter(|h| **h > 0).count() as i32;
    let chrome = 2 * PAD + fixed.iter().sum::<i32>() + GAP * (parts - 1).max(0);
    let room = (host.h - 2 * SCREEN_MARGIN - chrome - GAP).max(0);
    let shown_rows = detail_rows.min((room / (caption_h + DETAIL_GAP)).max(1));
    let details_h = if shown_rows > 0 {
        shown_rows * caption_h + (shown_rows - 1) * DETAIL_GAP
    } else {
        0
    };
    let card_h = (chrome + if details_h > 0 { GAP + details_h } else { 0 }).min(host.h);

    let mut frame = Frame::new((card_w, card_h).into());
    let bounds = frame.bounds();
    card(&mut frame, &ctx, bounds);
    let mut column = Column::new(PAD, PAD, w);

    // The request: its icon beside the heading and the message.
    let head = column.take(head_h);
    frame.icon(
        (ICON_ID, 0),
        rect(head.loc.x, head.loc.y, ICON, ICON),
        &crate::decor::IconSource {
            name: Some(model.icon_name().to_owned()),
            ..Default::default()
        },
    );
    let x = head.loc.x + ICON + GAP;
    frame.text(
        (TITLE, 0),
        rect(x, head.loc.y, text_w, title_h),
        strings::POLKIT_TITLE,
        theme.font(TextStyle::Title),
        theme.text,
        Align::Start,
    );
    frame.paragraph(
        (MESSAGE, 0),
        rect(x, head.loc.y + title_h + HEAD_GAP, text_w, lines * body_h),
        &model.message,
        theme.font(TextStyle::Body),
        theme.text_dim,
        theme.accent,
        lines as u16,
        Align::Start,
    );
    column.take(GAP);

    // Whom it authenticates as: a line, or a dropdown of the identities.
    if let Some(identity) = identities.get(model.identity.min(identities.len().saturating_sub(1))) {
        let who = column.take(who_h);
        let label = identity_label(identity);
        if several {
            dropdown(&mut frame, &ctx, IDENTITY, who, &label, model.choosing, true);
        } else {
            frame.text(
                (WHO, 0),
                who,
                &label,
                theme.font(TextStyle::Body),
                theme.text_dim,
                Align::Start,
            );
        }
        column.take(GAP);
    }
    if choices > 0 {
        for (index, identity) in identities.iter().enumerate() {
            let kind = if index == model.identity {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            };
            let choice = column.take(CHOICE_H);
            button(
                &mut frame,
                &ctx,
                choice_id(index),
                choice,
                &identity_label(identity),
                kind,
                true,
            );
            if index + 1 < identities.len() {
                column.take(CHOICE_GAP);
            }
        }
        column.take(GAP);
    }

    // The field: dots for a password, the text for an answer PAM allows in the open.
    let field = column.take(FIELD_H);
    let focused = state.focused == Some(FIELD);
    let radius = theme.control_radius.min(FIELD_H / 2) as f32;
    let border = if focused {
        theme.accent
    } else {
        theme.outline.with_alpha(255)
    };
    frame.fill((FIELD, 0), field, border, [radius; 4]);
    frame.fill(
        (FIELD, 1),
        crate::ui::kit::inset(field, 1),
        theme.tile,
        [radius - 1.0; 4],
    );
    let line = rect(
        field.loc.x + FIELD_PAD,
        field.loc.y + (FIELD_H - body_h) / 2,
        (field.size.w - 2 * FIELD_PAD).max(0),
        body_h,
    );
    let body = theme.font(TextStyle::Body);
    if model.echo {
        frame.text((FIELD, 2), line, model.text.text(), body, theme.text, Align::Start);
    } else {
        let dots = model.secret.chars().min(usize::from(text::MAX_DOTS));
        frame.dots((FIELD, 2), line, dots, body, theme.text, Align::Start);
    }
    if model.typed_chars() == 0 {
        let placeholder = match model.conversation {
            Conversation::Prompt => model.placeholder.as_str(),
            _ => strings::POLKIT_WAITING,
        };
        frame.text((FIELD, 3), line, placeholder, body, theme.text_dim, Align::Start);
    }
    frame.hit(FIELD, field, CursorIcon::Text);
    frame.text_stop(FIELD, field);

    // What PAM says, or that the password was wrong.
    if let Some(said) = &model.line {
        column.take(GAP);
        let colour = if said.error { theme.danger } else { theme.text_dim };
        frame.text((LINE, 0), column.take(line_h), &said.text, body, colour, Align::Start);
    }

    // The details: the action and what polkit adds.
    column.take(GAP);
    let toggle = column.take(DETAILS_H);
    let label = if model.details {
        strings::POLKIT_HIDE_DETAILS
    } else {
        strings::POLKIT_DETAILS
    };
    button(
        &mut frame,
        &ctx,
        DETAILS,
        rect(toggle.loc.x, toggle.loc.y, DETAILS_W, DETAILS_H),
        label,
        ButtonKind::Secondary,
        true,
    );
    if details_h > 0 {
        column.take(GAP);
        let key_w = w * DETAIL_KEY_SHARE / 100;
        let caption = theme.font(TextStyle::Caption);
        let rows = std::iter::once((strings::POLKIT_ACTION, model.request.action_id.as_str())).chain(
            model
                .request
                .details
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        for (index, (key, value)) in rows.take(shown_rows as usize).enumerate() {
            let row = column.take(caption_h);
            let id = (DETAIL, index as u8 * 2);
            frame.text(
                id,
                rect(row.loc.x, row.loc.y, key_w - GAP, caption_h),
                key,
                caption,
                theme.text_dim,
                Align::Start,
            );
            frame.text(
                (DETAIL, index as u8 * 2 + 1),
                rect(row.loc.x + key_w, row.loc.y, w - key_w, caption_h),
                value,
                caption,
                theme.text,
                Align::Start,
            );
            if index as i32 + 1 < shown_rows {
                column.take(DETAIL_GAP);
            }
        }
    }

    // Cancel and Authenticate, at the right (the button that answers is the accent one).
    column.take(GAP);
    let buttons = row_end(column.take(BUTTON_HEIGHT), &[BUTTON_W, BUTTON_W], BUTTON_GAP);
    button(
        &mut frame,
        &ctx,
        CANCEL,
        buttons[0],
        strings::POLKIT_CANCEL,
        ButtonKind::Secondary,
        true,
    );
    let ready = matches!(model.conversation, Conversation::Prompt | Conversation::Stopped);
    button(
        &mut frame,
        &ctx,
        CONFIRM,
        buttons[1],
        strings::POLKIT_AUTHENTICATE,
        ButtonKind::Primary,
        ready,
    );
    frame
}

// ---- the compositor's side -------------------------------------------------------------------

/// The polkit request on screen (or waiting in the modal manager), if one is.
#[derive(Debug, Default)]
pub struct PolkitUi {
    shown: Option<Rc<RefCell<Model>>>,
    /// The dialog hears nothing of the core's events: the core's own tests (S2 CORE.5), which
    /// play the part of the dialog themselves.
    #[cfg(test)]
    pub(crate) deaf: bool,
}

impl PolkitUi {
    /// The request whose dialog there is.
    pub fn shown(&self) -> Option<u64> {
        self.shown.as_ref().map(|model| model.borrow().req())
    }

    /// The dialog's state, for the tests and the preview.
    pub fn model(&self) -> Option<Rc<RefCell<Model>>> {
        self.shown.clone()
    }
}

impl Skarn {
    /// The core's polkit events for the dialog (L39): a request to show, PAM's prompts and
    /// lines, the end of a conversation, and the end of the request.
    pub(crate) fn panel_polkit_events(&mut self, events: &[PanelEvent]) {
        #[cfg(test)]
        if self.panel.polkit.deaf {
            return;
        }
        for event in events {
            if let PanelEvent::Polkit(event) = event {
                self.panel_polkit_event(event);
            }
        }
    }

    fn panel_polkit_event(&mut self, event: &PolkitEvent) {
        match event {
            PolkitEvent::Show(request) => self.panel_polkit_show(request),
            PolkitEvent::Closed { req } => self.panel_polkit_close(*req),
            PolkitEvent::Prompt { req, echo, text } => {
                if let Some(model) = self.panel_polkit_model(*req) {
                    model.borrow_mut().prompt(*echo, text);
                    self.panel_polkit_changed();
                }
            }
            PolkitEvent::Info { req, error, text } => {
                if let Some(model) = self.panel_polkit_model(*req) {
                    model.borrow_mut().info(*error, text);
                    self.panel_polkit_changed();
                }
            }
            PolkitEvent::Result { req, outcome } => {
                let Some(model) = self.panel_polkit_model(*req) else {
                    return;
                };
                match outcome {
                    PolkitOutcome::Authorised => self.panel_polkit_close(*req),
                    PolkitOutcome::Failed | PolkitOutcome::Error(_) => {
                        // The request is still pending in skarn-auth: try again, and say why.
                        let text = match outcome {
                            PolkitOutcome::Error(text) if !text.trim().is_empty() => text.trim().to_owned(),
                            _ => strings::POLKIT_FAILED.to_owned(),
                        };
                        let mut model = model.borrow_mut();
                        let restarts = model.restarts;
                        if restarts >= MAX_RESTARTS {
                            model.clear_field();
                            model.conversation = Conversation::Stopped;
                        } else {
                            let identity = model.identity;
                            model.restart(identity);
                            model.restarts = restarts + 1;
                        }
                        // The failure stays on the screen until the next answer goes.
                        model.line = Some(Line { text, error: true });
                        drop(model);
                        self.panel_polkit_changed();
                    }
                }
            }
        }
    }

    /// The state of request `req`'s dialog, when it is the one there is.
    fn panel_polkit_model(&self, req: u64) -> Option<Rc<RefCell<Model>>> {
        self.panel
            .polkit
            .shown
            .clone()
            .filter(|model| model.borrow().req() == req)
    }

    /// Shows `request`: the dialog is asked of the modal manager, and the conversation starts as
    /// the request's first identity. A refusal (eight dialogs up already) cancels the request.
    fn panel_polkit_show(&mut self, request: &PolkitRequest) {
        if let Some(old) = self.panel.polkit.shown.as_ref().map(|model| model.borrow().req()) {
            // Only one request is shown at a time; one that is left behind is gone.
            debug!(old, req = request.req, "a polkit dialog replaced by the next");
            self.panel_polkit_close(old);
        }
        let req = request.req;
        let model = Rc::new(RefCell::new(Model::new(request.clone())));
        self.panel.polkit.shown = Some(model.clone());
        self.ui_open(Modal::new(PolkitDialog::new(model)), ModalOwner::Polkit(req), None);
        if self.panel_polkit_model(req).is_some() {
            self.panel_polkit_start(req, 0);
        }
    }

    /// The request is over (authorised, or ended by polkit or skarn-auth): its dialog closes
    /// without an answer, whether it is up or waiting, and what it held is zeroed.
    fn panel_polkit_close(&mut self, req: u64) {
        let Some(model) = self.panel_polkit_model(req) else {
            return;
        };
        self.panel.polkit.shown = None;
        model.borrow_mut().clear_field();
        self.ui.remove_owner(ModalOwner::Polkit(req));
        self.ui_apply();
    }

    /// The dialog answered `req` cancelled (Esc, Cancel, or the manager could not show it): the
    /// request is cancelled in skarn-auth, and the next one is shown.
    pub(crate) fn panel_polkit_answered(&mut self, req: u64) {
        if let Some(model) = self.panel_polkit_model(req) {
            self.panel.polkit.shown = None;
            model.borrow_mut().clear_field();
        }
        self.panel_polkit_cancel(req);
    }

    /// The dialog's state changed: the visible dialog is laid out and drawn again.
    fn panel_polkit_changed(&mut self) {
        self.ui.refreshed(true);
        self.ui_apply();
    }

    /// What the dialog left for the panel (see the module documentation): the answer to send,
    /// the identity to start. From the start of every `ui_apply`, so at the end of every input
    /// event that reached the dialog.
    pub(crate) fn panel_polkit_drain(&mut self) {
        let Some(model) = self.panel.polkit.shown.clone() else {
            return;
        };
        let (req, effects) = {
            let mut model = model.borrow_mut();
            (model.req(), std::mem::take(&mut model.outbox))
        };
        for effect in effects {
            match effect {
                Effect::Respond(secret) => self.panel_polkit_respond(req, secret),
                Effect::Start(identity) => self.panel_polkit_start(req, identity),
            }
        }
    }

    /// The panel was switched off: its dialog goes, and skarn-auth with it.
    pub(crate) fn panel_polkit_off(&mut self) {
        if let Some(req) = self.panel.polkit.shown() {
            self.panel_polkit_close(req);
        }
    }
}

#[cfg(test)]
mod tests;
