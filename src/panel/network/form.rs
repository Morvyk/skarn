//! The two forms that take text (05 §2.8.2, §4.2): the password card, which asks for a Wi-Fi
//! password, either before the first connection to a secured network or when NetworkManager asks
//! again (a wrong password, `NetPrompt::retry`); and the hidden-network form (name, security,
//! password).
//!
//! **The password never leaves the kit's [`SecretEdit`]** until it is submitted: the field is a
//! locked, undumpable page that draws dots, has no reveal button (deliberately: revealing would put
//! the text into the text layout's buffers) and no selection or copy; paste is allowed, so a
//! password manager works. Submitting moves the page into a [`Secret`] without a copy, which goes
//! to the helper through the secret outbox ([`SecretOutbox`](crate::panel::core::SecretOutbox)),
//! never as an [`Intent`](crate::panel::component::Intent). The field is zeroed on submit, on
//! cancel, when the popup closes and after [`IDLE_CLEAR`] without a key.

use std::{cell::Cell, cell::RefCell, time::Duration};

use skarn_panel_proto::{
    Secret,
    panel::{HiddenSecurity, NetRowId, SecretKind, WifiSecurity},
};

use super::strings;
use crate::{
    panel::{component::Cx, theme::PanelText},
    ui::{
        UiKey,
        kit::{
            Align, Font, Frame, LINE_HEIGHT_SCALE, Rect, WidgetId,
            measure::TextMeasure,
            rect,
            text_edit::{FieldKey, TextEdit},
            widget_id,
            widgets::{
                ButtonKind, Ctx, button,
                entry::{ENTRY_HEIGHT, SecretEdit, SecretKey, entry, secret_entry},
            },
        },
    },
};

/// How long a password field is left alone before it is zeroed (the polkit dialog's rule).
pub const IDLE_CLEAR: Duration = Duration::from_secs(30);

/// The height of the password card.
pub const CARD_HEIGHT: i32 = 160;
/// The height of the hidden-network form (below the header).
pub const HIDDEN_HEIGHT: i32 = 260;

/// The height of a line of `font`.
fn line(font: Font) -> i32 {
    (font.size * LINE_HEIGHT_SCALE).ceil().max(1.0) as i32
}

const PAD: i32 = 12;
const BUTTON_H: i32 = 30;

pub const FIELD: WidgetId = widget_id("network/form/password");
pub const CONNECT: WidgetId = widget_id("network/form/connect");
pub const CANCEL: WidgetId = widget_id("network/form/cancel");
pub const SSID: WidgetId = widget_id("network/form/ssid");
pub const SECURITY_OPEN: WidgetId = widget_id("network/form/security/open");
pub const SECURITY_WPA: WidgetId = widget_id("network/form/security/wpa");
pub const SECURITY_SAE: WidgetId = widget_id("network/form/security/sae");
pub const TEXT: WidgetId = widget_id("network/form/text");

/// What a widget of a form is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormPart {
    Field,
    Connect,
    Cancel,
    Ssid,
    Security(HiddenSecurity),
}

/// What makes a password acceptable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// WPA and WPA3: 8 to 63 characters, or 64 hex digits (64 characters here: the helper checks
    /// that they are hex).
    Wpa,
    /// WEP: 5 or 13 characters, or 10 or 26 hex digits.
    Wep,
    /// 802.1X: anything but nothing.
    Any,
}

impl Rule {
    pub fn of_security(security: WifiSecurity) -> Rule {
        match security {
            WifiSecurity::Wep => Rule::Wep,
            _ => Rule::Wpa,
        }
    }

    pub fn of_kind(kind: SecretKind) -> Rule {
        match kind {
            SecretKind::WifiPsk => Rule::Wpa,
            SecretKind::WifiWep => Rule::Wep,
            SecretKind::Eap { .. } => Rule::Any,
        }
    }

    /// Whether `chars` typed characters can be a password.
    pub fn accepts(self, chars: usize) -> bool {
        match self {
            Rule::Wpa => (8..=64).contains(&chars),
            Rule::Wep => matches!(chars, 5 | 10 | 13 | 26),
            Rule::Any => chars > 0,
        }
    }

    /// What is wrong with the length so far, once something was typed.
    pub fn hint(self, chars: usize) -> Option<&'static str> {
        if chars == 0 || self.accepts(chars) {
            return None;
        }
        match self {
            Rule::Wpa => Some(strings::HINT_WPA),
            Rule::Wep => Some(strings::HINT_WEP),
            Rule::Any => None,
        }
    }
}

/// What a key did to a form's field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormKey {
    /// Not a key of the field: the popup's.
    Unused,
    /// The field took it.
    Used,
    /// Return: submit.
    Submit,
}

/// What the password card asks for.
pub struct CardTarget {
    /// The network's name.
    pub name: String,
    pub rule: Rule,
    /// NetworkManager is asking again: the password was wrong.
    pub retry: bool,
}

/// The hidden-network form's state.
#[derive(Debug)]
pub struct Hidden {
    pub ssid: TextEdit,
    pub security: HiddenSecurity,
}

impl Default for Hidden {
    fn default() -> Hidden {
        Hidden {
            // An SSID is at most 32 bytes.
            ssid: TextEdit::new(String::new(), 32),
            security: HiddenSecurity::WpaPsk,
        }
    }
}

/// The password field and the hidden form.
#[derive(Debug, Default)]
pub struct Form {
    secret: RefCell<SecretEdit>,
    /// When the last key went in, on the panel's clock ([`IDLE_CLEAR`]).
    typed: Cell<Option<Duration>>,
    /// The widget to give the keyboard to after the next layout.
    want_focus: Cell<Option<WidgetId>>,
    /// The network a first connection is being typed for.
    pub row: Option<NetRowId>,
    pub hidden: Hidden,
}

impl Form {
    pub fn chars(&self) -> usize {
        self.secret.borrow().chars()
    }

    /// Zeroes the field.
    pub fn clear(&self) {
        self.secret.borrow_mut().clear();
        self.typed.set(None);
    }

    /// The password field is wanted for `row`.
    pub fn open_connect(&mut self, row: NetRowId) {
        self.clear();
        self.row = Some(row);
        self.want_focus.set(Some(FIELD));
    }

    /// The card goes away: the field is zeroed.
    pub fn close(&mut self) {
        self.clear();
        self.row = None;
    }

    /// The hidden form opens empty.
    pub fn start_hidden(&mut self) {
        self.clear();
        self.hidden = Hidden::default();
        self.want_focus.set(Some(SSID));
    }

    /// The widget that wants the keyboard (spent by asking).
    pub fn take_focus_request(&self) -> Option<WidgetId> {
        self.want_focus.take()
    }

    /// Wants the focus on the password field next (a prompt arrived).
    pub fn focus_field(&self) {
        self.want_focus.set(Some(FIELD));
    }

    /// Zeroes a field left alone for [`IDLE_CLEAR`]; whether it did.
    pub fn expire(&self, now: Duration) -> bool {
        match self.typed.get() {
            Some(typed) if now >= typed + IDLE_CLEAR && self.chars() > 0 => {
                self.clear();
                true
            }
            _ => false,
        }
    }

    /// Whether the clock must tick for the idle rule.
    pub fn counting(&self) -> bool {
        self.chars() > 0
    }

    /// The password, moved out of the field (which is left empty); `None` for an empty field.
    pub fn take_secret(&self) -> Option<Secret> {
        if self.chars() == 0 {
            return None;
        }
        self.typed.set(None);
        self.secret.borrow_mut().take().ok()
    }

    /// `key` while `focus` is on a field of the form.
    pub fn key(&mut self, focus: Option<WidgetId>, key: &UiKey, now: Duration) -> FormKey {
        match focus {
            Some(FIELD) => match SecretEdit::key(key) {
                Some(SecretKey::Submit) => FormKey::Submit,
                Some(other) => {
                    self.secret.borrow_mut().apply(other);
                    self.typed.set(Some(now));
                    FormKey::Used
                }
                None => FormKey::Unused,
            },
            Some(SSID) => match TextEdit::field_key(key) {
                Some(FieldKey::Edit(edit)) => {
                    self.hidden.ssid.apply(edit);
                    FormKey::Used
                }
                // The panel reads the clipboard and hands the text to `paste`.
                Some(FieldKey::Paste | FieldKey::Copy | FieldKey::Cut) => FormKey::Used,
                None => FormKey::Unused,
            },
            _ => FormKey::Unused,
        }
    }

    /// Pasted text into the focused field (the first line only).
    pub fn paste(&mut self, focus: Option<WidgetId>, text: &str, now: Duration) -> bool {
        let line = text.split('\n').next().unwrap_or_default().trim_end_matches('\r');
        match focus {
            Some(FIELD) => {
                let mut changed = false;
                for c in line.chars().filter(|c| !c.is_control()) {
                    changed |= self.secret.borrow_mut().apply(SecretKey::Insert(c));
                }
                if changed {
                    self.typed.set(Some(now));
                }
                changed
            }
            Some(SSID) => self.hidden.ssid.insert_str(line),
            _ => false,
        }
    }

    /// Whether the hidden form can be submitted.
    pub fn hidden_ready(&self) -> bool {
        let ssid = self.hidden.ssid.text();
        !ssid.is_empty()
            && ssid.len() <= 32
            && (self.hidden.security == HiddenSecurity::Open || Rule::Wpa.accepts(self.chars()))
    }

    // ---- drawing -----------------------------------------------------------------------------

    /// The password card in `area`: who it is for, the field, what is wrong with it, Cancel and
    /// Connect.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_card(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        measure: &mut TextMeasure<'_>,
        cx: &Cx<'_>,
        area: Rect,
        target: &CardTarget,
        enabled: bool,
    ) -> Vec<(WidgetId, FormPart)> {
        let theme = cx.theme;
        let mut parts = Vec::new();
        frame.fill((TEXT, 0), area, theme.card, [8.0; 4]);
        let x = area.loc.x + PAD;
        let w = area.size.w - 2 * PAD;
        let strong = theme.font(PanelText::Strong);
        let caption = theme.font(PanelText::Caption);
        let mut y = area.loc.y + 10;
        frame.text(
            (TEXT, 1),
            rect(x, y, w, line(strong)),
            &strings::password_for(&target.name),
            strong,
            theme.text,
            Align::Start,
        );
        y += line(strong);
        let (status, colour) = if target.retry {
            (strings::WRONG_PASSWORD_RETRY, theme.negative)
        } else {
            (strings::PASSWORD_ASK, theme.subtext)
        };
        frame.text(
            (TEXT, 2),
            rect(x, y, w, line(caption)),
            status,
            caption,
            colour,
            Align::Start,
        );
        y += line(caption) + 6;
        let field = rect(x, y, w, ENTRY_HEIGHT);
        let focused = ctx.state.focused == Some(FIELD);
        secret_entry(
            frame,
            ctx,
            measure,
            FIELD,
            field,
            &self.secret.borrow(),
            strings::PASSWORD_PLACEHOLDER,
            focused,
        );
        parts.push((FIELD, FormPart::Field));
        y += ENTRY_HEIGHT + 4;
        if let Some(hint) = target.rule.hint(self.chars()) {
            frame.text(
                (TEXT, 3),
                rect(x, y, w, line(caption)),
                hint,
                caption,
                theme.neutral,
                Align::Start,
            );
        }
        y += line(caption) + 6;
        let valid = target.rule.accepts(self.chars());
        let cancel = rect(x + w - 96 - 8 - 88, y, 88, BUTTON_H);
        button(
            frame,
            ctx,
            CANCEL,
            cancel,
            strings::CANCEL,
            ButtonKind::Secondary,
            enabled,
        );
        parts.push((CANCEL, FormPart::Cancel));
        let connect = rect(x + w - 96, y, 96, BUTTON_H);
        button(
            frame,
            ctx,
            CONNECT,
            connect,
            strings::CONNECT,
            ButtonKind::Primary,
            enabled && valid,
        );
        parts.push((CONNECT, FormPart::Connect));
        parts
    }

    /// The hidden-network form in `area` (below the header).
    pub fn draw_hidden(
        &self,
        frame: &mut Frame,
        ctx: &Ctx<'_>,
        measure: &mut TextMeasure<'_>,
        cx: &Cx<'_>,
        area: Rect,
        enabled: bool,
    ) -> Vec<(WidgetId, FormPart)> {
        let theme = cx.theme;
        let mut parts = Vec::new();
        let x = area.loc.x + PAD;
        let w = area.size.w - 2 * PAD;
        let caption = theme.font(PanelText::Caption);
        let mut y = area.loc.y + 4;
        let label = |frame: &mut Frame, part: u8, y: i32, text: &str| {
            frame.text(
                (TEXT, part),
                rect(x, y, w, line(caption)),
                text,
                caption,
                theme.subtext,
                Align::Start,
            );
        };
        label(frame, 10, y, strings::HIDDEN_NAME);
        y += line(caption) + 2;
        entry(
            frame,
            ctx,
            measure,
            SSID,
            rect(x, y, w, ENTRY_HEIGHT),
            &self.hidden.ssid,
            strings::HIDDEN_NAME_PLACEHOLDER,
            ctx.state.focused == Some(SSID),
        );
        parts.push((SSID, FormPart::Ssid));
        y += ENTRY_HEIGHT + 8;
        label(frame, 11, y, strings::HIDDEN_SECURITY);
        y += line(caption) + 2;
        let each = (w - 2 * 6) / 3;
        for (index, (widget, security, text)) in [
            (SECURITY_OPEN, HiddenSecurity::Open, strings::SECURITY_OPEN),
            (SECURITY_WPA, HiddenSecurity::WpaPsk, strings::SECURITY_WPA),
            (SECURITY_SAE, HiddenSecurity::Sae, strings::SECURITY_SAE),
        ]
        .into_iter()
        .enumerate()
        {
            let kind = if self.hidden.security == security {
                ButtonKind::Primary
            } else {
                ButtonKind::Secondary
            };
            button(
                frame,
                ctx,
                widget,
                rect(x + index as i32 * (each + 6), y, each, BUTTON_H),
                text,
                kind,
                enabled,
            );
            parts.push((widget, FormPart::Security(security)));
        }
        y += BUTTON_H + 8;
        if self.hidden.security != HiddenSecurity::Open {
            label(frame, 12, y, strings::PASSWORD_LABEL);
            y += line(caption) + 2;
            secret_entry(
                frame,
                ctx,
                measure,
                FIELD,
                rect(x, y, w, ENTRY_HEIGHT),
                &self.secret.borrow(),
                strings::PASSWORD_PLACEHOLDER,
                ctx.state.focused == Some(FIELD),
            );
            parts.push((FIELD, FormPart::Field));
            y += ENTRY_HEIGHT + 2;
            if let Some(hint) = Rule::Wpa.hint(self.chars()) {
                frame.text(
                    (TEXT, 13),
                    rect(x, y, w, line(caption)),
                    hint,
                    caption,
                    theme.neutral,
                    Align::Start,
                );
            }
        }
        let y = area.loc.y + area.size.h - BUTTON_H - 8;
        button(
            frame,
            ctx,
            CONNECT,
            rect(x + w - 96, y, 96, BUTTON_H),
            strings::CONNECT,
            ButtonKind::Primary,
            enabled && self.hidden_ready(),
        );
        parts.push((CONNECT, FormPart::Connect));
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_must_fit_its_security() {
        assert!(!Rule::Wpa.accepts(7) && Rule::Wpa.accepts(8) && Rule::Wpa.accepts(63) && Rule::Wpa.accepts(64));
        assert!(!Rule::Wpa.accepts(65) && !Rule::Wpa.accepts(0));
        for (chars, ok) in [
            (4, false),
            (5, true),
            (10, true),
            (12, false),
            (13, true),
            (26, true),
            (27, false),
        ] {
            assert_eq!(Rule::Wep.accepts(chars), ok, "{chars}");
        }
        assert!(Rule::Any.accepts(1) && !Rule::Any.accepts(0));
        assert_eq!(Rule::of_security(WifiSecurity::Wep), Rule::Wep);
        assert_eq!(Rule::of_security(WifiSecurity::Sae), Rule::Wpa);
        assert_eq!(Rule::of_kind(SecretKind::WifiWep), Rule::Wep);
    }

    #[test]
    fn the_hint_says_what_is_wrong_only_once_something_is_typed() {
        assert_eq!(Rule::Wpa.hint(0), None);
        assert!(Rule::Wpa.hint(3).unwrap().contains("8 to 63"));
        assert_eq!(Rule::Wpa.hint(8), None);
        assert!(Rule::Wep.hint(6).unwrap().contains("5 or 13"));
        assert_eq!(Rule::Any.hint(0), None);
    }

    #[test]
    fn a_field_left_alone_is_zeroed_and_a_taken_secret_leaves_it_empty() {
        let mut form = Form::default();
        let start = Duration::from_secs(100);
        assert!(form.paste(Some(FIELD), "skarn-test-password\nsecond line", start));
        assert_eq!(form.chars(), 19, "the first line only");
        assert!(form.counting());
        assert!(!form.expire(start + Duration::from_secs(29)));
        assert!(form.expire(start + IDLE_CLEAR));
        assert_eq!(form.chars(), 0);

        form.paste(Some(FIELD), "skarn-test-password", start);
        let secret = form.take_secret().expect("a secret");
        assert_eq!(secret.expose(), b"skarn-test-password");
        assert_eq!(form.chars(), 0, "the page moved out");
        assert!(form.take_secret().is_none());
        // The form prints no content.
        form.paste(Some(FIELD), "skarn-test-password", start);
        assert!(!format!("{form:?}").contains("skarn-test-password"));
    }

    #[test]
    fn the_hidden_form_needs_a_name_and_a_usable_password_unless_open() {
        let mut form = Form::default();
        let now = Duration::ZERO;
        assert!(!form.hidden_ready());
        form.paste(Some(SSID), "Ghost", now);
        assert!(!form.hidden_ready(), "WPA needs a password");
        form.paste(Some(FIELD), "short", now);
        assert!(!form.hidden_ready());
        form.paste(Some(FIELD), "er-enough", now);
        assert!(form.hidden_ready());
        form.hidden.security = HiddenSecurity::Open;
        form.clear();
        assert!(form.hidden_ready(), "an open network has no password");
        // An SSID is at most 32 bytes: the field takes no more.
        form.hidden.ssid.insert_str(&"x".repeat(40));
        assert!(form.hidden.ssid.text().len() <= 32);
    }

    #[test]
    fn a_form_asks_for_the_focus_once() {
        let mut form = Form::default();
        form.open_connect(NetRowId(3));
        assert_eq!(form.row, Some(NetRowId(3)));
        assert_eq!(form.take_focus_request(), Some(FIELD));
        assert_eq!(form.take_focus_request(), None);
        form.start_hidden();
        assert_eq!(form.take_focus_request(), Some(SSID));
        form.close();
        assert_eq!(form.row, None);
    }
}
